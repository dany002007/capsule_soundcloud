use thiserror::Error;

#[derive(Debug, Error)]
pub enum AdtsError {
    #[error("AAC: {0}")]
    Bad(String),
}

pub const SAMPLE_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

#[derive(Debug, Clone, Copy)]
pub struct AacInfo {
    pub object_type: u8,
    pub sample_rate_index: u8,
    pub sample_rate: u32,
    pub channels: u8,
}

/// AudioSpecificConfig из esds. Поддерживаем AAC-LC (AOT 2), как отдаёт SoundCloud.
pub fn parse_asc(asc: &[u8]) -> Result<AacInfo, AdtsError> {
    if asc.len() < 2 {
        return Err(AdtsError::Bad("ASC короче 2 байт".into()));
    }
    let object_type = asc[0] >> 3;
    if object_type == 31 {
        return Err(AdtsError::Bad("расширенный AOT не поддержан".into()));
    }
    let sample_rate_index = ((asc[0] & 0x07) << 1) | (asc[1] >> 7);
    if sample_rate_index == 15 {
        return Err(AdtsError::Bad("explicit sample rate не поддержан".into()));
    }
    let sample_rate = *SAMPLE_RATES
        .get(sample_rate_index as usize)
        .ok_or_else(|| AdtsError::Bad(format!("sample rate index {sample_rate_index}")))?;
    let channels = (asc[1] >> 3) & 0x0F;
    if channels == 0 {
        return Err(AdtsError::Bad("channel configuration = 0".into()));
    }
    Ok(AacInfo {
        object_type,
        sample_rate_index,
        sample_rate,
        channels,
    })
}

/// 7-байтовый ADTS-заголовок без CRC. Нужен, если кадры отдаются демаксеру ADTS;
/// наш AacDecoder принимает сырые кадры, но заголовок пригодится для отладки/MP3-веток.
#[allow(dead_code)]
pub fn adts_header(info: &AacInfo, payload_len: usize) -> Result<[u8; 7], AdtsError> {
    let frame_len = payload_len + 7;
    if frame_len > 0x1FFF {
        return Err(AdtsError::Bad("ADTS-кадр больше 8191 байта".into()));
    }
    if info.object_type == 0 || info.object_type > 4 {
        return Err(AdtsError::Bad(format!(
            "AOT {} не выражается в ADTS profile",
            info.object_type
        )));
    }
    let profile = info.object_type - 1;
    let mut h = [0u8; 7];
    h[0] = 0xFF;
    h[1] = 0xF1; // MPEG-4, layer 0, без CRC
    h[2] = (profile << 6) | (info.sample_rate_index << 2) | ((info.channels >> 2) & 0x01);
    h[3] = ((info.channels & 0x03) << 6) | (((frame_len >> 11) & 0x03) as u8);
    h[4] = ((frame_len >> 3) & 0xFF) as u8;
    h[5] = (((frame_len & 0x07) << 5) as u8) | 0x1F;
    h[6] = 0xFC;
    Ok(h)
}
