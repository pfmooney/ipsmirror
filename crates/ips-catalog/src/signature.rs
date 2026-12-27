// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use ips_types::{ContentHash, Digest, HashAlgorithm, Hasher};
use serde::Deserialize;

use crate::attrs::{non_null_string, sha1};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SignatureError {
    #[error("catalog file has no signature to verify")]
    Unsigned,
    #[error("catalog file does not end with a valid signature")]
    Malformed,
    #[error("unsupported catalog signature algorithm {0}")]
    UnsupportedAlgorithm(HashAlgorithm),
    #[error("catalog file has signature {actual}, expected {expected}")]
    Mismatch {
        expected: ContentHash,
        actual: ContentHash,
    },
}

const KEY: &[u8] = b"\"_SIGNATURE\":";

/// Verifies a complete catalog file in its original form, and returns its
/// signature. This detects corruption; it does not authenticate the source.
///
/// Both the signature inside the file and `listed`, the one that
/// `catalog.attrs` has for it, must match if they exist. Having neither is an
/// error. For `catalog.attrs` itself, `listed` is `None`.
///
/// `listed`, if provided, must be a SHA-1 digest.
pub fn verify(file: &[u8], listed: Option<&Digest>) -> Result<Digest, SignatureError> {
    if let Some(listed) = listed
        && listed.algorithm() != HashAlgorithm::Sha1
    {
        return Err(SignatureError::UnsupportedAlgorithm(listed.algorithm()));
    }
    let (signed, embedded) = split_signature(file)?;
    if embedded.is_none() && listed.is_none() {
        return Err(SignatureError::Unsigned);
    }

    let mut hasher = Hasher::new(HashAlgorithm::Sha1);
    match signed {
        Signed::WholeFile => hasher.update(file),
        Signed::Prefix(prefix) => {
            hasher.update(prefix);
            hasher.update(b"}\n");
        }
    }
    let actual = hasher.finish();

    for expected in embedded.iter().chain(listed) {
        if *expected != actual {
            return Err(SignatureError::Mismatch {
                expected: expected.value().clone(),
                actual: actual.value().clone(),
            });
        }
    }
    Ok(actual)
}

enum Signed<'a> {
    WholeFile,
    /// The file up to the signature, to be completed with a closing brace.
    Prefix(&'a [u8]),
}

/// The signature is computed over the file before it is added as the last
/// member of the outermost object:
///
/// ```text
/// {"a":1}
/// {"a":1,"_SIGNATURE":{"sha-1":"..."}}
/// ```
fn split_signature(file: &[u8]) -> Result<(Signed<'_>, Option<Digest>), SignatureError> {
    #[derive(Deserialize)]
    struct Signatures {
        #[serde(default, rename = "sha-1", deserialize_with = "non_null_string")]
        sha1: Option<String>,
    }

    // Quotes are escaped in JSON strings, so this cannot match inside a value.
    let Some(start) = file.windows(KEY.len()).rposition(|window| window == KEY) else {
        return Ok((Signed::WholeFile, None));
    };
    let tail = file[start + KEY.len()..]
        .strip_suffix(b"}\n")
        .ok_or(SignatureError::Malformed)?;
    if !tail.trim_ascii_start().starts_with(b"{") {
        return Err(SignatureError::Malformed);
    }
    let signatures: Signatures =
        serde_json::from_slice(tail).map_err(|_| SignatureError::Malformed)?;
    let embedded = signatures
        .sha1
        .map(|value| sha1(&value))
        .transpose()
        .map_err(|_| SignatureError::Malformed)?;

    let prefix = &file[..start];
    if !prefix.starts_with(b"{") {
        return Err(SignatureError::Malformed);
    }
    let prefix = if prefix == b"{" {
        prefix
    } else {
        let stripped = prefix.strip_suffix(b",").ok_or(SignatureError::Malformed)?;
        if stripped == b"{" {
            return Err(SignatureError::Malformed);
        }
        stripped
    };
    Ok((Signed::Prefix(prefix), embedded))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(data: &[u8]) -> Digest {
        let mut hasher = Hasher::new(HashAlgorithm::Sha1);
        hasher.update(data);
        hasher.finish()
    }

    fn sign(unsigned: &str) -> String {
        let body = unsigned.strip_suffix("}\n").unwrap();
        let comma = if body == "{" { "" } else { "," };
        let hash = digest(unsigned.as_bytes());
        format!(
            "{body}{comma}\"_SIGNATURE\":{{\"sha-1\":\"{}\"}}}}\n",
            hash.value()
        )
    }

    #[test]
    fn valid() {
        for unsigned in ["{}\n", "{\"a\":{\"b\":[1]}}\n", "{\"a\":\"_SIGNATURE\"}\n"] {
            let expected = digest(unsigned.as_bytes());
            let signed = sign(unsigned);
            assert_eq!(verify(signed.as_bytes(), None), Ok(expected.clone()));
            assert_eq!(
                verify(signed.as_bytes(), Some(&expected)),
                Ok(expected.clone())
            );
            // Only listed in `catalog.attrs`
            assert_eq!(
                verify(unsigned.as_bytes(), Some(&expected)),
                Ok(expected.clone())
            );
            assert_eq!(
                verify(unsigned.as_bytes(), None),
                Err(SignatureError::Unsigned)
            );
        }
    }

    #[test]
    fn mismatch() {
        let signed = sign("{\"a\":1}\n");
        let changed = signed.replace(":1", ":2");
        let other = digest(b"other");
        for (file, listed) in [(&changed, None), (&signed, Some(&other))] {
            assert!(matches!(
                verify(file.as_bytes(), listed),
                Err(SignatureError::Mismatch { .. })
            ));
        }
    }

    #[test]
    fn malformed() {
        let signed = sign("{\"a\":1}\n");
        let empty_hash = digest(b"{}\n");
        let obj_hash = digest(b"{\"a\":1}\n");
        let hash = digest(b"");
        let missing_comma = format!(
            "{{\"a\":1\"_SIGNATURE\":{{\"sha-1\":\"{}\"}}}}\n",
            obj_hash.value()
        );
        let leading_comma = format!(
            "{{,\"_SIGNATURE\":{{\"sha-1\":\"{}\"}}}}\n",
            empty_hash.value()
        );
        let no_open_brace = format!(
            "\"_SIGNATURE\":{{\"sha-1\":\"{}\"}}}}\n",
            digest(b"}\n").value()
        );
        let no_newline = signed.strip_suffix('\n').unwrap();
        let trailing_space = format!("{signed} ");
        for file in [
            &signed[..signed.len() - 2],
            no_newline,
            &trailing_space,
            &missing_comma,
            &leading_comma,
            &no_open_brace,
            &signed.replace("}}", "},\"b\":2}"),
            &format!("{{\"a\":{signed}}}"),
            "{\"_SIGNATURE\":",
            "{\"_SIGNATURE\":{\"sha-1\":\"x\"}}\n",
            "{\"_SIGNATURE\":{\"sha-1\":null}}\n",
            "{\"_SIGNATURE\":[]}\n",
        ] {
            assert_eq!(
                verify(file.as_bytes(), Some(&hash)),
                Err(SignatureError::Malformed),
                "{file}"
            );
        }
        assert_eq!(verify(b"", None), Err(SignatureError::Unsigned));

        let sha256 = Digest::new(HashAlgorithm::Sha256, "a".repeat(64).parse().unwrap()).unwrap();
        assert_eq!(
            verify(signed.as_bytes(), Some(&sha256)),
            Err(SignatureError::UnsupportedAlgorithm(HashAlgorithm::Sha256))
        );
    }

    #[test]
    fn unknown_signature_type_only() {
        assert_eq!(
            verify(b"{\"_SIGNATURE\":{\"new\":\"x\"}}\n", None),
            Err(SignatureError::Unsigned)
        );
    }
}
