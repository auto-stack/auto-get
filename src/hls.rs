use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use url::Url;

pub const PROTOCOL: &str = "autoget.hls/1";
pub const MANIFEST_LIMIT: usize = 1024 * 1024;
pub const PART_LIMIT: u64 = 64 * 1024 * 1024;
pub const PAYLOAD_LIMIT: u64 = 4 * 1024 * 1024 * 1024;
const MAX_PARTS: usize = 4096;
const MAX_OPTIONS: usize = 32;
const MAX_DURATION: f64 = 4.0 * 3600.0;

#[derive(Clone, Debug)]
pub struct Error(pub &'static str, pub &'static str);

impl Error {
    fn invalid() -> Self {
        Self(
            "hls_invalid_manifest",
            "Malformed or ambiguous HLS playlist",
        )
    }

    pub fn unsupported(message: &'static str) -> Self {
        Self("hls_unsupported", message)
    }

    pub fn limit() -> Self {
        Self("hls_limit", "The HLS download exceeds a resource limit")
    }
}

#[derive(Clone, Serialize)]
pub struct Choice {
    pub id: usize,
    pub label: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub audio_language: Option<String>,
    pub default: bool,
    #[serde(skip)]
    pub video: Url,
    #[serde(skip)]
    pub audio: Option<Url>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Graph {
    pub video: Track,
    pub audio: Option<Track>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Track {
    pub sequence: u64,
    pub init: Option<String>,
    pub segments: Vec<Segment>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub uri: String,
    pub duration: f64,
}

impl Track {
    pub fn duration(&self) -> f64 {
        self.segments.iter().map(|part| part.duration).sum()
    }
}

fn attrs(line: &str) -> Result<BTreeMap<&str, &str>, Error> {
    let mut fields = BTreeMap::new();
    let mut remaining = line;
    while !remaining.is_empty() {
        let (name, value) = remaining.split_once('=').ok_or_else(Error::invalid)?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'-')
        {
            return Err(Error::invalid());
        }
        let (value, tail) = if let Some(quoted) = value.strip_prefix('"') {
            let (value, tail) = quoted.split_once('"').ok_or_else(Error::invalid)?;
            if !tail.is_empty() && !tail.starts_with(',') {
                return Err(Error::invalid());
            }
            (value, tail.strip_prefix(',').unwrap_or_default())
        } else {
            value.split_once(',').unwrap_or((value, ""))
        };
        if value.is_empty()
            || value.chars().any(char::is_control)
            || fields.insert(name, value).is_some()
        {
            return Err(Error::invalid());
        }
        remaining = tail;
    }
    Ok(fields)
}

pub fn url(input: &str) -> Result<Url, Error> {
    if input.len() > 4096 || input.chars().any(|c| c.is_control() || c == '\\') {
        return Err(Error::invalid());
    }
    let parsed = Url::parse(input).map_err(|_| Error::invalid())?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.has_host()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return Err(Error(
            "hls_network_policy",
            "An HLS URL is outside the allowed HTTP(S) policy",
        ));
    }
    Ok(parsed)
}

fn join(base: &Url, input: &str) -> Result<Url, Error> {
    if input.chars().any(|c| c.is_control() || c == '\\') || input.contains("{$") {
        return Err(Error::invalid());
    }
    url(base.join(input).map_err(|_| Error::invalid())?.as_str())
}

fn lines(text: &str) -> Result<impl Iterator<Item = &str>, Error> {
    let mut lines = text.lines();
    if lines.next() != Some("#EXTM3U") {
        return Err(Error::invalid());
    }
    Ok(lines.filter(|line| !line.is_empty()))
}

fn tag(line: &str) -> (&str, &str) {
    line.split_once(':').unwrap_or((line, ""))
}

fn encrypted(value: &str) -> Result<(), Error> {
    let values = attrs(value)?;
    if values.len() != 1 || values.get("METHOD") != Some(&"NONE") {
        return Err(Error("hls_encrypted", "Encrypted HLS is unsupported"));
    }
    Ok(())
}

pub fn choices(text: &str, base: &Url) -> Result<Vec<Choice>, Error> {
    if !lines(text)?.any(|line| line.starts_with("#EXT-X-STREAM-INF:")) {
        track(text, base)?;
        return Ok(vec![Choice {
            id: 1,
            label: "Source quality".into(),
            width: None,
            height: None,
            audio_language: None,
            default: true,
            video: base.clone(),
            audio: None,
        }]);
    }
    struct Audio<'a> {
        group: &'a str,
        label: &'a str,
        language: Option<&'a str>,
        default: bool,
        uri: Option<Url>,
    }
    let mut video = Vec::new();
    let mut audio = Vec::new();
    let mut next = None;
    for line in lines(text)? {
        if !line.starts_with('#') {
            video.push((next.take().ok_or_else(Error::invalid)?, join(base, line)?));
            if video.len() > MAX_OPTIONS {
                return Err(Error::limit());
            }
            continue;
        }
        let (name, value) = tag(line);
        match name {
            "#EXT-X-STREAM-INF" if next.is_none() => next = Some(attrs(value)?),
            "#EXT-X-MEDIA" => {
                let fields = attrs(value)?;
                if fields.get("TYPE") != Some(&"AUDIO") {
                    continue;
                }
                audio.push(Audio {
                    group: fields.get("GROUP-ID").ok_or_else(Error::invalid)?,
                    label: fields.get("NAME").ok_or_else(Error::invalid)?,
                    language: fields.get("LANGUAGE").copied(),
                    default: fields.get("DEFAULT") == Some(&"YES"),
                    uri: fields.get("URI").map(|v| join(base, v)).transpose()?,
                });
                if audio.len() > MAX_OPTIONS {
                    return Err(Error::limit());
                }
            }
            "#EXT-X-SESSION-KEY" | "#EXT-X-KEY" => {
                return Err(Error("hls_encrypted", "Encrypted HLS is unsupported"))
            }
            "#EXT-X-VERSION"
            | "#EXT-X-INDEPENDENT-SEGMENTS"
            | "#EXT-X-I-FRAME-STREAM-INF"
            | "#EXT-X-SESSION-DATA" => {}
            _ if name.starts_with("#EXT") => {
                return Err(Error::unsupported("Unsupported HLS master playlist tag"))
            }
            _ => {}
        }
    }
    if next.is_some() {
        return Err(Error::invalid());
    }
    let mut result = Vec::new();
    for (variant, uri) in video {
        if variant.get("CODECS").is_some_and(|codecs| {
            let mut avc = false;
            let mut aac = false;
            for codec in codecs.split(',').map(str::trim) {
                avc |= codec.starts_with("avc1.") || codec.starts_with("avc3.");
                aac |= codec.starts_with("mp4a.40.");
            }
            !(avc && aac)
        }) {
            continue;
        }
        let bitrate: u64 = variant
            .get("BANDWIDTH")
            .ok_or_else(Error::invalid)?
            .parse()
            .map_err(|_| Error::invalid())?;
        let resolution = variant
            .get("RESOLUTION")
            .map(|value| {
                let (width, height) = value.split_once('x').ok_or_else(Error::invalid)?;
                let width: u32 = width.parse().map_err(|_| Error::invalid())?;
                let height: u32 = height.parse().map_err(|_| Error::invalid())?;
                if width == 0 || height == 0 || width > 4096 || height > 2160 {
                    return Err(Error::limit());
                }
                Ok((width, height))
            })
            .transpose()?;
        let label = resolution.map_or_else(
            || format!("{} kb/s", bitrate / 1000),
            |(w, h)| format!("{w}x{h}"),
        );
        let mut add = |audio: Option<&Audio<'_>>| {
            let audio_language = audio.and_then(|audio| audio.language.map(str::to_owned));
            let label = audio.map_or_else(
                || label.clone(),
                |audio| format!("{label} · {}", audio.label),
            );
            result.push(Choice {
                id: result.len() + 1,
                label,
                width: resolution.map(|(w, _)| w),
                height: resolution.map(|(_, h)| h),
                audio_language,
                default: audio.is_none_or(|audio| audio.default),
                video: uri.clone(),
                audio: audio.and_then(|audio| audio.uri.clone()),
            });
        };
        if let Some(group) = variant.get("AUDIO") {
            let mut found = false;
            for audio in audio.iter().filter(|audio| audio.group == *group) {
                found = true;
                add(Some(audio));
            }
            if !found {
                return Err(Error::invalid());
            }
        } else {
            add(None);
        }
        if result.len() > MAX_OPTIONS {
            return Err(Error::limit());
        }
    }
    if result.is_empty() {
        return Err(Error::unsupported("No H.264/AAC variant is available"));
    }
    let default = result.iter().position(|choice| choice.default).unwrap_or(0);
    for (index, choice) in result.iter_mut().enumerate() {
        choice.default = index == default;
    }
    Ok(result)
}

pub fn track(text: &str, base: &Url) -> Result<Track, Error> {
    let mut sequence = None;
    let mut init = None;
    let mut segments = Vec::new();
    let mut duration = None;
    let mut total_duration = 0.0;
    let mut end = false;
    for line in lines(text)? {
        if !line.starts_with('#') {
            let duration = duration.take().ok_or_else(Error::invalid)?;
            if end {
                return Err(Error::invalid());
            }
            segments.push(Segment {
                uri: join(base, line)?.to_string(),
                duration,
            });
            total_duration += duration;
            if segments.len() > MAX_PARTS || total_duration > MAX_DURATION {
                return Err(Error::limit());
            }
            continue;
        }
        let (name, value) = tag(line);
        match name {
            "#EXTINF" if !end && duration.is_none() => {
                let (value, _) = value.split_once(',').ok_or_else(Error::invalid)?;
                let seconds: f64 = value.parse().map_err(|_| Error::invalid())?;
                if !seconds.is_finite() || seconds <= 0.0 || seconds > 120.0 {
                    return Err(Error::invalid());
                }
                duration = Some(seconds);
            }
            "#EXT-X-MEDIA-SEQUENCE" if sequence.is_none() && segments.is_empty() && !end => {
                sequence = Some(value.parse::<u64>().map_err(|_| Error::invalid())?);
            }
            "#EXT-X-MAP" if !end && segments.is_empty() && init.is_none() => {
                let values = attrs(value)?;
                if values.len() != 1 {
                    return Err(Error::unsupported(
                        "Ranged HLS initialization is unsupported",
                    ));
                }
                init = Some(join(base, values.get("URI").ok_or_else(Error::invalid)?)?.to_string());
            }
            "#EXT-X-ENDLIST" if !end && duration.is_none() && value.is_empty() => end = true,
            "#EXT-X-KEY" if segments.is_empty() && init.is_none() && !end => encrypted(value)?,
            "#EXT-X-KEY" => encrypted(value)?,
            "#EXT-X-VERSION"
            | "#EXT-X-TARGETDURATION"
            | "#EXT-X-PLAYLIST-TYPE"
            | "#EXT-X-INDEPENDENT-SEGMENTS"
            | "#EXT-X-PROGRAM-DATE-TIME" => {}
            _ if name.starts_with("#EXT") => {
                return Err(Error::unsupported(
                    "Unsupported HLS media playlist tag or layout",
                ))
            }
            _ => {}
        }
    }
    if !end {
        return Err(Error("hls_live", "An ended HLS VOD playlist is required"));
    }
    if segments.is_empty() || duration.is_some() {
        return Err(Error::invalid());
    }
    Ok(Track {
        sequence: sequence.unwrap_or(0),
        init,
        segments,
    })
}
