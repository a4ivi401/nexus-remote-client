//! H.264 encode/decode via OpenH264 (built from source, no system deps).
//!
//! The encoder downsizes large (HiDPI) screens with an integer box filter,
//! which keeps text legible, and produces Annex-B access units.
#![deny(unsafe_code)]

use anyhow::{Context, Result};
use openh264::OpenH264API;
use openh264::decoder::Decoder;
use openh264::encoder::{
    BitRate, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, RateControlMode,
    UsageType,
};
use openh264::formats::{RgbaSliceU8, YUVBuffer, YUVSource};
use openh264_sys2::{ENCODER_OPTION_BITRATE, SBitrateInfo, SPATIAL_LAYER_ALL};

#[derive(Clone, Copy, Debug)]
pub struct EncoderSettings {
    /// Longest side after downscaling.
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
}

impl Default for EncoderSettings {
    fn default() -> Self {
        Self {
            max_width: 1920,
            max_height: 1200,
            fps: 30,
            bitrate_kbps: 6000,
        }
    }
}

pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub width: u32,
    pub height: u32,
}

pub struct VideoEncoder {
    settings: EncoderSettings,
    enc: Option<(Encoder, u32, u32)>,
    yuv: Option<YUVBuffer>,
    scaled: Vec<u8>,
}

impl VideoEncoder {
    pub fn new(settings: EncoderSettings) -> Self {
        Self {
            settings,
            enc: None,
            yuv: None,
            scaled: Vec::new(),
        }
    }

    /// Output size for a given input size: integer box downscale until it
    /// fits, rounded down to even dimensions (H.264 4:2:0 requirement).
    pub fn output_size(&self, w: u32, h: u32) -> (u32, u32, u32) {
        let mut f = 1;
        while w / f > self.settings.max_width || h / f > self.settings.max_height {
            f += 1;
        }
        ((w / f) & !1, (h / f) & !1, f)
    }

    /// Encode one RGBA frame. Returns `None` if the encoder skipped it.
    pub fn encode(
        &mut self,
        rgba: &[u8],
        w: u32,
        h: u32,
        force_keyframe: bool,
    ) -> Result<Option<EncodedFrame>> {
        let (ow, oh, f) = self.output_size(w, h);
        anyhow::ensure!(ow >= 16 && oh >= 16, "frame too small: {w}x{h}");

        let src: &[u8] = if f == 1 && ow == w && oh == h {
            rgba
        } else {
            box_downscale(rgba, w, h, f, ow, oh, &mut self.scaled);
            &self.scaled
        };

        let mut new_stream = false;
        if !matches!(self.enc, Some((_, ew, eh)) if ew == ow && eh == oh) {
            let cfg = EncoderConfig::new()
                .usage_type(UsageType::ScreenContentRealTime)
                .rate_control_mode(RateControlMode::Bitrate)
                .bitrate(BitRate::from_bps(self.settings.bitrate_kbps * 1000))
                .max_frame_rate(FrameRate::from_hz(self.settings.fps as f32))
                .intra_frame_period(IntraFramePeriod::from_num_frames(self.settings.fps * 10))
                .skip_frames(true)
                .adaptive_quantization(false)
                .background_detection(false);
            let enc = Encoder::with_api_config(OpenH264API::from_source(), cfg)
                .context("creating H.264 encoder")?;
            self.enc = Some((enc, ow, oh));
            self.yuv = None;
            new_stream = true;
        }
        let (enc, _, _) = self.enc.as_mut().unwrap();

        let slice = RgbaSliceU8::new(src, (ow as usize, oh as usize));
        match &mut self.yuv {
            Some(y) => y.read_rgba8(slice),
            None => self.yuv = Some(YUVBuffer::from_rgba8_source(slice)),
        }
        if force_keyframe && !new_stream {
            enc.force_intra_frame();
        }
        let bs = enc
            .encode(self.yuv.as_ref().unwrap())
            .context("H.264 encode")?;
        let keyframe = match bs.frame_type() {
            FrameType::IDR | FrameType::I => true,
            FrameType::Skip | FrameType::Invalid => return Ok(None),
            _ => false,
        };
        let data = bs.to_vec();
        if data.is_empty() {
            return Ok(None);
        }
        Ok(Some(EncodedFrame {
            data,
            keyframe,
            width: ow,
            height: oh,
        }))
    }

    /// Change the target bitrate of the running stream (no keyframe).
    pub fn set_bitrate_kbps(&mut self, kbps: u32) {
        if kbps == self.settings.bitrate_kbps {
            return;
        }
        self.settings.bitrate_kbps = kbps;
        let Some((enc, _, _)) = &mut self.enc else {
            return;
        };
        let mut info = SBitrateInfo {
            iLayer: SPATIAL_LAYER_ALL,
            iBitrate: kbps.saturating_mul(1000).min(i32::MAX as u32) as i32,
        };
        // SAFETY: the encoder is alive, and ENCODER_OPTION_BITRATE takes a
        // pointer to SBitrateInfo that is only read during the call.
        #[allow(unsafe_code)]
        let rc = unsafe {
            enc.raw_api()
                .set_option(ENCODER_OPTION_BITRATE, (&raw mut info).cast())
        };
        if rc != 0 {
            tracing::debug!("live bitrate change refused ({rc}); restarting the encoder");
            self.enc = None; // recreated (with a keyframe) on next frame
        }
    }

    /// Change the frame rate the encoder budgets for (restarts the stream).
    pub fn set_fps(&mut self, fps: u32) {
        if fps != self.settings.fps {
            self.settings.fps = fps;
            self.enc = None;
        }
    }
}

/// Average `f`×`f` blocks of RGBA pixels.
fn box_downscale(src: &[u8], w: u32, _h: u32, f: u32, ow: u32, oh: u32, out: &mut Vec<u8>) {
    out.resize((ow * oh * 4) as usize, 0);
    let n = f * f;
    let stride = (w * 4) as usize;
    for oy in 0..oh {
        for ox in 0..ow {
            let mut acc = [0u32; 4];
            for dy in 0..f {
                let row = ((oy * f + dy) as usize) * stride;
                for dx in 0..f {
                    let i = row + ((ox * f + dx) * 4) as usize;
                    acc[0] += src[i] as u32;
                    acc[1] += src[i + 1] as u32;
                    acc[2] += src[i + 2] as u32;
                }
            }
            let o = ((oy * ow + ox) * 4) as usize;
            out[o] = (acc[0] / n) as u8;
            out[o + 1] = (acc[1] / n) as u8;
            out[o + 2] = (acc[2] / n) as u8;
            out[o + 3] = 255;
        }
    }
}

pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub struct VideoDecoder {
    dec: Decoder,
}

impl VideoDecoder {
    pub fn new() -> Result<Self> {
        Ok(Self {
            dec: Decoder::with_api_config(OpenH264API::from_source(), Default::default())
                .context("creating H.264 decoder")?,
        })
    }

    /// Decode one Annex-B access unit.
    pub fn decode(&mut self, au: &[u8]) -> Result<Option<DecodedFrame>> {
        let Some(yuv) = self.dec.decode(au).context("H.264 decode")? else {
            return Ok(None);
        };
        let (w, h) = yuv.dimensions();
        let mut rgba = vec![0u8; w * h * 4];
        yuv.write_rgba8(&mut rgba);
        Ok(Some(DecodedFrame {
            width: w as u32,
            height: h as u32,
            rgba,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(w: u32, h: u32, t: u32) -> Vec<u8> {
        let mut v = vec![255u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                v[i] = ((x + t) % 256) as u8;
                v[i + 1] = (y % 256) as u8;
                v[i + 2] = 128;
            }
        }
        v
    }

    #[test]
    fn output_size_downscales_hidpi() {
        let e = VideoEncoder::new(EncoderSettings::default());
        assert_eq!(e.output_size(1920, 1080), (1920, 1080, 1));
        assert_eq!(e.output_size(2880, 1800), (1440, 900, 2));
        assert_eq!(e.output_size(5120, 2880), (1706, 960, 3));
        assert_eq!(e.output_size(1367, 769), (1366, 768, 1));
    }

    #[test]
    fn live_bitrate_change() {
        // Noise is incompressible, so the size follows the target bitrate.
        let mut x = 1u32;
        let mut noise = |n: usize| -> Vec<u8> {
            (0..n)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    x as u8
                })
                .collect()
        };
        let (w, h) = (640, 360);
        let mut enc = VideoEncoder::new(EncoderSettings::default());
        let mut run = |enc: &mut VideoEncoder| {
            let mut bytes = 0;
            for _ in 0..30 {
                let px = noise((w * h * 4) as usize);
                if let Some(f) = enc.encode(&px, w, h, false).unwrap() {
                    bytes += f.data.len();
                }
            }
            bytes
        };
        let high = run(&mut enc);
        enc.set_bitrate_kbps(500);
        assert!(enc.enc.is_some(), "must not restart the encoder");
        let low = run(&mut enc);
        assert!(low * 2 < high, "{low} vs {high}");
    }

    #[test]
    fn roundtrip() {
        let mut enc = VideoEncoder::new(EncoderSettings::default());
        let mut dec = VideoDecoder::new().unwrap();
        let (w, h) = (320, 240);
        let mut decoded = 0;
        for t in 0..10 {
            let f = enc.encode(&pattern(w, h, t), w, h, false).unwrap().unwrap();
            if t == 0 {
                assert!(f.keyframe);
            }
            if let Some(d) = dec.decode(&f.data).unwrap() {
                assert_eq!((d.width, d.height), (w, h));
                // Lossy, but colours should be roughly preserved.
                let px = (100 * w as usize + 50) * 4;
                assert!((d.rgba[px + 2] as i32 - 128).abs() < 20);
                decoded += 1;
            }
        }
        assert!(decoded >= 9);
        let k = enc.encode(&pattern(w, h, 11), w, h, true).unwrap().unwrap();
        assert!(k.keyframe);
    }
}
