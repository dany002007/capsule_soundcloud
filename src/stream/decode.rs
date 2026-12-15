use symphonia::core::audio::{Channels, SampleBuffer, SignalSpec};
use symphonia::core::codecs::{CodecParameters, Decoder, DecoderOptions, CODEC_TYPE_AAC};
use symphonia::core::formats::Packet;

use super::adts::{parse_asc, AacInfo, AdtsError};

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("ASC: {0}")]
    Asc(#[from] AdtsError),
    #[error("AAC-декодер: {0}")]
    Setup(String),
    #[error("AAC-декод: {0}")]
    Codec(String),
}

/// Потоковый AAC-декодер: на вход — сырые AAC-кадры из fMP4 (без ADTS-заголовка).
pub struct AacStream {
    decoder: Box<dyn Decoder>,
    info: AacInfo,
    ts: u64,
}

impl AacStream {
    pub fn new(asc: &[u8]) -> Result<Self, DecodeError> {
        let info = parse_asc(asc)?;
        if info.object_type != 2 {
            return Err(DecodeError::Setup(format!(
                "AOT {} не поддержан (нужен AAC-LC)",
                info.object_type
            )));
        }
        if info.channels > 2 {
            return Err(DecodeError::Setup(format!(
                "{} каналов — поддержано не больше 2",
                info.channels
            )));
        }
        let channels = if info.channels == 1 {
            Channels::FRONT_CENTRE
        } else {
            Channels::FRONT_LEFT | Channels::FRONT_RIGHT
        };
        let mut params = CodecParameters::new();
        params
            .for_codec(CODEC_TYPE_AAC)
            .with_sample_rate(info.sample_rate)
            .with_channels(channels)
            .with_extra_data(asc.into());
        let decoder = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .map_err(|e| DecodeError::Setup(e.to_string()))?;
        Ok(Self {
            decoder,
            info,
            ts: 0,
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.info.sample_rate
    }

    pub fn channels(&self) -> u8 {
        self.info.channels
    }

    /// Декодирует один AAC-кадр в interleaved i16.
    pub fn decode_frame(&mut self, data: &[u8]) -> Result<Vec<i16>, DecodeError> {
        let packet = Packet::new_from_slice(0, self.ts, 1024, data);
        self.ts += 1024;
        let decoded = self
            .decoder
            .decode(&packet)
            .map_err(|e| DecodeError::Codec(e.to_string()))?;
        let spec = *decoded.spec();
        let frames = decoded.frames();
        if frames == 0 {
            return Ok(Vec::new());
        }
        let mut buf = SampleBuffer::<i16>::new(frames as u64, spec);
        buf.copy_interleaved_ref(decoded);
        Ok(buf.samples().to_vec())
    }
}

/// Спека канала для панели/логов.
#[allow(dead_code)]
pub fn spec_of(asc: &[u8]) -> Result<SignalSpec, DecodeError> {
    let info = parse_asc(asc)?;
    let channels = if info.channels == 1 {
        Channels::FRONT_CENTRE
    } else {
        Channels::FRONT_LEFT | Channels::FRONT_RIGHT
    };
    Ok(SignalSpec::new(info.sample_rate, channels))
}
