use thiserror::Error;

#[derive(Debug, Error)]
pub enum HlsError {
    #[error("некорректный m3u8: {0}")]
    Parse(String),
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Segment {
    pub url: String,
    pub duration_ms: u64,
    /// Начало сегмента от начала трека.
    pub start_ms: u64,
}

#[derive(Debug, Clone)]
pub struct Playlist {
    pub map_url: Option<String>,
    pub segments: Vec<Segment>,
    pub total_ms: u64,
}

impl Playlist {
    pub fn parse(text: &str) -> Result<Self, HlsError> {
        let mut map_url = None;
        let mut segments: Vec<Segment> = Vec::new();
        let mut pending_ms: Option<u64> = None;
        let mut start_ms = 0u64;

        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
                map_url = attr(rest, "URI");
            } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
                let dur = rest
                    .split(',')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .parse::<f64>()
                    .map_err(|e| HlsError::Parse(format!("EXTINF '{rest}': {e}")))?;
                if !dur.is_finite() || dur <= 0.0 {
                    return Err(HlsError::Parse(format!("странная длительность {dur}")));
                }
                pending_ms = Some((dur * 1000.0).round() as u64);
            } else if !line.starts_with('#') {
                let duration_ms = pending_ms
                    .take()
                    .ok_or_else(|| HlsError::Parse("сегмент без EXTINF".into()))?;
                segments.push(Segment {
                    url: line.to_string(),
                    duration_ms,
                    start_ms,
                });
                start_ms += duration_ms;
            }
        }

        if segments.is_empty() {
            return Err(HlsError::Parse("нет ни одного сегмента".into()));
        }
        Ok(Playlist {
            map_url,
            segments,
            total_ms: start_ms,
        })
    }

    pub fn index_at(&self, pos_ms: u64) -> usize {
        if pos_ms == 0 {
            return 0;
        }
        match self.segments.binary_search_by(|s| s.start_ms.cmp(&pos_ms)) {
            Ok(i) => i,
            Err(0) => 0,
            Err(i) => i - 1,
        }
    }

    #[allow(dead_code)]
    pub fn offset_in_segment(&self, index: usize, pos_ms: u64) -> u64 {
        self.segments
            .get(index)
            .map(|s| pos_ms.saturating_sub(s.start_ms))
            .unwrap_or(0)
    }
}

/// Достаёт значение атрибута из `URI="..."`.
fn attr(input: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let start = input.find(&needle)? + needle.len();
    let rest = &input[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}
