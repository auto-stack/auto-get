use percent_encoding::percent_decode_str;
use url::Url;

/// A validated HTTP(S) source for a full-file download.
pub struct Source(Url);

impl Source {
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub fn origin_key(&self) -> String {
        self.0.origin().ascii_serialization()
    }
    pub fn parse(input: &str) -> Result<Self, &'static str> {
        let mut url = Url::parse(input).map_err(|_| "expected an HTTP(S) URL")?;
        if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
            return Err("expected an HTTP(S) URL");
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err("URL credentials are unsupported");
        }
        url.set_fragment(None);
        Ok(Self(url))
    }

    pub fn suggested_filename(&self) -> Result<String, &'static str> {
        const INVALID: &str = "URL has an invalid filename. Specify a path with -O";

        let segment = self.0.path().rsplit('/').next().unwrap_or_default();
        if segment.is_empty() {
            return Ok("index.html".to_owned());
        }
        let name = percent_decode_str(segment)
            .decode_utf8()
            .map_err(|_| INVALID)?;
        if name.ends_with(['.', ' '])
            || name.chars().any(|character| {
                character.is_control()
                    || matches!(
                        character,
                        '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
                    )
            })
            || is_windows_device_name(&name)
        {
            return Err(INVALID);
        }
        Ok(name.into_owned())
    }
}

pub fn is_windows_device_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}
