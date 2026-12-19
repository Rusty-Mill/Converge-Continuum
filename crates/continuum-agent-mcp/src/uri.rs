//! Resource URIs of event streams: `continuum-events:///<repository>/<stream>`,
//! each name percent-encoded (every byte but `A-Z a-z 0-9 - . _ ~`).

use continuum_ports::{RepositoryId, Stream, StreamName};

const PREFIX: &str = "continuum-events:///";
/// The URI template advertised for stream resources.
pub const TEMPLATE: &str = "continuum-events:///{repository}/{stream}";

fn encode(text: &str, out: &mut String) {
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
}

fn decode(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut iter = text.bytes();
    while let Some(b) = iter.next() {
        if b != b'%' {
            bytes.push(b);
            continue;
        }
        let hi = char::from(iter.next()?).to_digit(16)?;
        let lo = char::from(iter.next()?).to_digit(16)?;
        bytes.push(u8::try_from(hi * 16 + lo).ok()?);
    }
    String::from_utf8(bytes).ok()
}

/// The URI naming `stream`.
pub fn stream_uri(stream: &Stream) -> String {
    let mut out = PREFIX.to_owned();
    encode(stream.repository.as_str(), &mut out);
    out.push('/');
    encode(stream.name.as_str(), &mut out);
    out
}

/// The stream a URI names, or `None` if it is not a valid stream URI.
pub fn parse_uri(uri: &str) -> Option<Stream> {
    let (repository, name) = uri.strip_prefix(PREFIX)?.split_once('/')?;
    Some(Stream {
        repository: RepositoryId::new(decode(repository)?).ok()?,
        name: StreamName::new(decode(name)?).ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_names_with_separators() {
        let stream = Stream {
            repository: RepositoryId::new("repo:mill/a b").expect("repo"),
            name: StreamName::new("jobs/claims%é").expect("name"),
        };
        let uri = stream_uri(&stream);
        assert_eq!(
            uri,
            "continuum-events:///repo%3Amill%2Fa%20b/jobs%2Fclaims%25%C3%A9"
        );
        assert_eq!(parse_uri(&uri), Some(stream));
    }

    #[test]
    fn refuses_malformed_uris() {
        for bad in [
            "continuum-events:///only",
            "continuum-events:///r/",
            "continuum-events:///r/%zz",
            "continuum-events:///r/%FF",
            "other:///r/s",
        ] {
            assert_eq!(parse_uri(bad), None, "{bad}");
        }
    }
}
