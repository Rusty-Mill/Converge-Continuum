//! Payload schema 1 of the cost event: big endian, length-prefixed, strict.
//! One report has one encoding.

use continuum_journal::RecordedEvent;
use continuum_kernel::ChangeId;
use continuum_ports::Principal;

use crate::{Model, Purpose, Report, Spend};

/// Journal event kind. The name carries the label: a reported, not measured, cost.
pub const KIND: &str = "agent-cost.reported";
/// Payload schema written and read by this crate.
pub const SCHEMA: u16 = 1;

const STREAM_PREFIX: &str = "agent-cost/";

/// One report as recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recorded {
    /// The authenticated principal that reported it.
    pub reporter: Principal,
    pub report: Report,
}

/// The journal stream of `change`'s reports.
pub(crate) fn stream_name(change: &ChangeId) -> String {
    format!("{STREAM_PREFIX}{}", hex(change.digest()))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn encode(reporter: &Principal, report: &Report) -> Vec<u8> {
    let mut out = Vec::new();
    // Both texts are bounded by their types: at most 256 and 64 bytes.
    out.extend_from_slice(&(reporter.as_str().len() as u16).to_be_bytes());
    out.extend_from_slice(reporter.as_str().as_bytes());
    out.extend_from_slice(&report.change.schema_version().to_be_bytes());
    out.push(report.change.hash_algorithm());
    out.extend_from_slice(report.change.digest());
    out.push(match report.purpose {
        Purpose::Produce => 1,
        Purpose::Rework => 2,
    });
    // A model name is never empty, so length 0 is "not reported".
    let model = report.model.as_ref().map_or("", Model::as_str);
    out.push(model.len() as u8);
    out.extend_from_slice(model.as_bytes());
    for quantity in report.spend.quantities() {
        match quantity {
            None => out.push(0),
            Some(n) => {
                out.push(1);
                out.extend_from_slice(&n.to_be_bytes());
            }
        }
    }
    out
}

/// Read a journal event. `None` for an event of another kind; `Some(Err)` for a
/// cost event that is malformed, of an unknown schema or on another change's stream.
pub fn decode(event: &RecordedEvent) -> Option<Result<Recorded, &'static str>> {
    if event.kind.as_str() != KIND {
        return None;
    }
    if event.schema != SCHEMA {
        return Some(Err("unknown schema"));
    }
    Some(payload(&event.payload).and_then(|recorded| {
        if event.stream.as_str() != stream_name(&recorded.report.change) {
            return Err("on another change's stream");
        }
        Ok(recorded)
    }))
}

fn payload(bytes: &[u8]) -> Result<Recorded, &'static str> {
    let mut r = Reader(bytes);
    let len = usize::from(u16::from_be_bytes(r.array()?));
    let reporter = Principal::new(r.text(len)?).map_err(|_| "reporter")?;
    let schema = u16::from_be_bytes(r.array()?);
    let [hash] = r.array()?;
    let change = ChangeId::from_parts(schema, hash, r.array()?).map_err(|_| "change id")?;
    let purpose = match r.array()? {
        [1] => Purpose::Produce,
        [2] => Purpose::Rework,
        _ => return Err("purpose"),
    };
    let [len] = r.array()?;
    let model = match len {
        0 => None,
        n => Some(Model::new(r.text(usize::from(n))?).map_err(|_| "model")?),
    };
    let spend = Spend {
        input_tokens: r.quantity()?,
        output_tokens: r.quantity()?,
        cache_read_tokens: r.quantity()?,
        cache_write_tokens: r.quantity()?,
        cost_micro_usd: r.quantity()?,
    };
    if !spend.valid() {
        return Err("quantity over its bound");
    }
    if !r.0.is_empty() {
        return Err("trailing bytes");
    }
    Ok(Recorded {
        reporter,
        report: Report {
            change,
            purpose,
            model,
            spend,
        },
    })
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], &'static str> {
        let (head, rest) = self.0.split_at_checked(n).ok_or("truncated")?;
        self.0 = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], &'static str> {
        self.take(N)?.try_into().map_err(|_| "truncated")
    }

    fn text(&mut self, len: usize) -> Result<&'a str, &'static str> {
        std::str::from_utf8(self.take(len)?).map_err(|_| "text is not UTF-8")
    }

    fn quantity(&mut self) -> Result<Option<u64>, &'static str> {
        match self.array()? {
            [0] => Ok(None),
            [1] => Ok(Some(u64::from_be_bytes(self.array()?))),
            _ => Err("quantity tag"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> (Principal, Report) {
        let report = Report {
            change: ChangeId::from_parts(1, 1, [7; 32]).expect("change id"),
            purpose: Purpose::Rework,
            model: Some(Model::new("model-a").expect("model")),
            spend: Spend {
                input_tokens: Some(0),
                output_tokens: Some(12),
                cost_micro_usd: Some(1_500),
                ..Spend::default()
            },
        };
        (Principal::new("agent:a").expect("principal"), report)
    }

    #[test]
    fn round_trips_and_keeps_zero_apart_from_missing() {
        let (reporter, report) = sample();
        let back = payload(&encode(&reporter, &report)).expect("decode");
        assert_eq!(back.reporter, reporter);
        assert_eq!(back.report, report);
        assert_eq!(back.report.spend.input_tokens, Some(0));
        assert_eq!(back.report.spend.cache_read_tokens, None);
    }

    #[test]
    fn refuses_every_truncation_and_trailing_bytes() {
        let (reporter, report) = sample();
        let mut bytes = encode(&reporter, &report);
        for n in 0..bytes.len() {
            assert!(payload(&bytes[..n]).is_err(), "prefix of {n} bytes");
        }
        bytes.push(0);
        assert_eq!(payload(&bytes), Err("trailing bytes"));
    }

    #[test]
    fn refuses_a_quantity_over_the_bound() {
        let (reporter, mut report) = sample();
        report.spend.output_tokens = Some(crate::MAX_QUANTITY + 1);
        assert_eq!(
            payload(&encode(&reporter, &report)),
            Err("quantity over its bound")
        );
    }
}
