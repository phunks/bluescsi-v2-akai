const STANDARD_PREFIX: &[u8] = &[
    0x03, 0x00, 0x01, 0x01, 0x20, 0x00, 0x00, 0x00, b'A', b'K', b'A', b'I', b' ', b'E', b'M', b'I',
];
const STANDARD_S3200XL: &[u8] = b"S3200XL SAMPLER ";
const STANDARD_CD3000XL: &[u8] = b"CD3000XL SAMPLER";
const STANDARD_REVISION: &[u8] = b"2.00";

const LEGACY_PREFIX: &[u8] = &[0xc7, 0x00, 0x00, 0x00, 0x06, 0x01, 0x48];

/// Sampler model identified from an INQUIRY reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SamplerModel {
    /// Akai S3000XL.
    S3000XL,
    /// Akai S3200XL.
    S3200XL,
    /// Akai CD3000XL.
    CD3000XL,
    /// Unrecognized or malformed INQUIRY reply.
    Unknown,
}

fn standard(raw: &[u8]) -> Option<SamplerModel> {
    if raw.len() != 36 || &raw[..16] != STANDARD_PREFIX || &raw[32..36] != STANDARD_REVISION {
        return None;
    }
    match &raw[16..32] {
        product if product == STANDARD_S3200XL => Some(SamplerModel::S3200XL),
        product if product == STANDARD_CD3000XL => Some(SamplerModel::CD3000XL),
        _ => None,
    }
}

fn legacy(raw: &[u8]) -> Option<SamplerModel> {
    if raw.len() != 11 || &raw[..7] != LEGACY_PREFIX {
        return None;
    }
    match raw[9] {
        0x0b => Some(SamplerModel::S3000XL),
        0x0c => Some(SamplerModel::S3200XL),
        0x0d => Some(SamplerModel::CD3000XL),
        _ => None,
    }
}

pub(crate) fn model(raw: &[u8]) -> SamplerModel {
    standard(raw)
        .or_else(|| legacy(raw))
        .unwrap_or(SamplerModel::Unknown)
}

pub(crate) fn permits_mixed(raw: &[u8]) -> bool {
    if raw.len() == 11 && &raw[..7] == LEGACY_PREFIX && raw[9] == 0x0d && &raw[7..9] == b"\x10\x34"
    {
        return true;
    }
    matches!(standard(raw), Some(SamplerModel::CD3000XL))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn standard(product: &[u8], revision: &[u8]) -> Vec<u8> {
        let mut raw = STANDARD_PREFIX.to_vec();
        raw.extend_from_slice(product);
        raw.extend_from_slice(revision);
        raw
    }

    fn legacy(version: [u8; 2], model: u8, channel: u8) -> Vec<u8> {
        let mut raw = LEGACY_PREFIX.to_vec();
        raw.extend_from_slice(&version);
        raw.push(model);
        raw.push(channel);
        raw
    }

    #[test]
    fn recognizes_exact_standard_inquiries() {
        assert_eq!(
            model(&standard(b"S3200XL SAMPLER ", b"2.00")),
            SamplerModel::S3200XL
        );
        assert_eq!(
            model(&standard(b"CD3000XL SAMPLER", b"2.00")),
            SamplerModel::CD3000XL
        );
    }

    #[test]
    fn rejects_inexact_standard_inquiries() {
        assert_eq!(
            model(&standard(b"S3200XL SAMPLER ", b"1.50")),
            SamplerModel::Unknown
        );
        assert_eq!(
            model(&standard(b"UNKNOWN SAMPLER ", b"2.00")),
            SamplerModel::Unknown
        );
        let mut wrong_vendor = standard(b"CD3000XL SAMPLER", b"2.00");
        wrong_vendor[8] = b'X';
        assert_eq!(model(&wrong_vendor), SamplerModel::Unknown);
        let mut short = standard(b"CD3000XL SAMPLER", b"2.00");
        short.pop();
        assert_eq!(model(&short), SamplerModel::Unknown);
    }

    #[test]
    fn recognizes_legacy_inquiries() {
        assert_eq!(model(&legacy([0x10, 0x32], 0x0b, 7)), SamplerModel::S3000XL);
        assert_eq!(model(&legacy([0x10, 0x32], 0x0c, 7)), SamplerModel::S3200XL);
        assert_eq!(
            model(&legacy([0x10, 0x34], 0x0d, 7)),
            SamplerModel::CD3000XL
        );
        assert_eq!(model(&legacy([0x10, 0x34], 0x0e, 7)), SamplerModel::Unknown);
        let mut wrong_prefix = legacy([0x10, 0x34], 0x0d, 7);
        wrong_prefix[0] = 0xc6;
        assert_eq!(model(&wrong_prefix), SamplerModel::Unknown);
        let mut short = legacy([0x10, 0x34], 0x0d, 7);
        short.pop();
        assert_eq!(model(&short), SamplerModel::Unknown);
    }

    #[test]
    fn permits_mixed_only_for_supported_cd3000xl_versions() {
        assert!(permits_mixed(&standard(b"CD3000XL SAMPLER", b"2.00")));
        assert!(!permits_mixed(&standard(b"S3200XL SAMPLER ", b"2.00")));
        assert!(permits_mixed(&legacy([0x10, 0x34], 0x0d, 7)));
        assert!(!permits_mixed(&legacy([0x10, 0x35], 0x0d, 7)));
        assert!(!permits_mixed(&legacy([0x10, 0x34], 0x0b, 7)));
        assert!(!permits_mixed(&legacy([0x10, 0x34], 0x0c, 7)));
        assert!(!permits_mixed(&[]));
    }
}
