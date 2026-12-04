//! Reversible source ranges stay small enough to preserve process body budgets.
use super::OutputSourceRanges;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _, ser::Error as _};
use std::io::{Read as _, Write as _};

pub(super) const MAX_PROOF_BYTES: usize = 8 * 1024 * 1024;

pub(super) fn serialize<S: Serializer>(
    source: &Option<OutputSourceRanges>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let Some(source) = source else {
        return serializer.serialize_none();
    };
    let proof = PackedRanges {
        bytes: source.bytes,
        lines: source.lines,
        retained_bytes: pack(&source.retained_bytes).map_err(S::Error::custom)?,
        retained_lines: pack(&source.retained_lines).map_err(S::Error::custom)?,
        complete: source.complete,
    };
    let bytes = rmp_serde::to_vec(&proof).map_err(S::Error::custom)?;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(&bytes).map_err(S::Error::custom)?;
    let encoded = STANDARD.encode(encoder.finish().map_err(S::Error::custom)?);
    serializer.serialize_str(&format!("v1:{encoded}"))
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<OutputSourceRanges>, D::Error> {
    let Some(encoded) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let encoded = encoded
        .strip_prefix("v1:")
        .filter(|text| text.len() <= MAX_PROOF_BYTES)
        .ok_or_else(|| D::Error::custom("invalid source range proof version or size"))?;
    let compressed = STANDARD.decode(encoded).map_err(D::Error::custom)?;
    let mut bytes = Vec::new();
    flate2::read::ZlibDecoder::new(compressed.as_slice())
        .take(MAX_PROOF_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(D::Error::custom)?;
    if bytes.len() > MAX_PROOF_BYTES {
        return Err(D::Error::custom(
            "source range proof exceeds its size limit",
        ));
    }
    let proof: PackedRanges = rmp_serde::from_slice(&bytes).map_err(D::Error::custom)?;
    Ok(Some(OutputSourceRanges {
        bytes: proof.bytes,
        lines: proof.lines,
        retained_bytes: unpack(proof.retained_bytes, proof.bytes).map_err(D::Error::custom)?,
        retained_lines: unpack(proof.retained_lines, proof.lines).map_err(D::Error::custom)?,
        complete: proof.complete,
    }))
}

// Relative offsets keep repeated selection shapes compact without discarding
// any byte or line coordinate. There is no omission arithmetic in this codec.
#[derive(Serialize, Deserialize)]
struct PackedRanges {
    bytes: usize,
    lines: usize,
    retained_bytes: Vec<(usize, usize)>,
    retained_lines: Vec<(usize, usize)>,
    complete: bool,
}

fn pack(ranges: &[std::ops::Range<usize>]) -> Result<Vec<(usize, usize)>, &'static str> {
    let mut end = 0;
    ranges
        .iter()
        .map(|range| {
            let gap = range
                .start
                .checked_sub(end)
                .ok_or("unordered source ranges")?;
            let length = range
                .end
                .checked_sub(range.start)
                .filter(|length| *length > 0)
                .ok_or("empty or reversed source range")?;
            end = range.end;
            Ok((gap, length))
        })
        .collect()
}

fn unpack(
    ranges: Vec<(usize, usize)>,
    limit: usize,
) -> Result<Vec<std::ops::Range<usize>>, &'static str> {
    let mut end = 0usize;
    ranges
        .into_iter()
        .map(|(gap, length)| {
            let start = end.checked_add(gap).ok_or("source range overflow")?;
            end = start
                .checked_add(length)
                .filter(|end| *end <= limit && length > 0)
                .ok_or("invalid source range bounds")?;
            Ok(start..end)
        })
        .collect()
}
