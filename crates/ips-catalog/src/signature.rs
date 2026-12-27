// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use ips_types::{ContentHash, Digest, HashAlgorithm, Hasher};
use serde::Deserialize;

use crate::attrs::sha1;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SignatureError {
    #[error("catalog file has no signature to verify")]
    Unsigned,
    #[error("catalog file does not end with a valid signature")]
    Malformed,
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
pub fn verify(file: &[u8], listed: Option<&Digest>) -> Result<Digest, SignatureError> {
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
        #[serde(rename = "sha-1")]
        sha1: Option<String>,
    }

    // Quotes are escaped in JSON strings, so this cannot match inside a value.
    let Some(start) = file.windows(KEY.len()).rposition(|window| window == KEY) else {
        return Ok((Signed::WholeFile, None));
    };
    let signatures: Signatures = file[start + KEY.len()..]
        .trim_ascii_end()
        .strip_suffix(b"}")
        .and_then(|json| serde_json::from_slice(json).ok())
        .ok_or(SignatureError::Malformed)?;
    let embedded = signatures
        .sha1
        .map(|value| sha1(&value))
        .transpose()
        .map_err(|_| SignatureError::Malformed)?;

    let prefix = &file[..start];
    let prefix = prefix.strip_suffix(b",").unwrap_or(prefix);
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
        let hash = digest(b"");
        for file in [
            &signed[..signed.len() - 2],
            &signed.replace("}}", "},\"b\":2}"),
            &format!("{{\"a\":{signed}}}"),
            "{\"_SIGNATURE\":",
            "{\"_SIGNATURE\":{\"sha-1\":\"x\"}}",
            "{\"_SIGNATURE\":[]}",
        ] {
            assert_eq!(
                verify(file.as_bytes(), Some(&hash)),
                Err(SignatureError::Malformed),
                "{file}"
            );
        }
        assert_eq!(verify(b"", None), Err(SignatureError::Unsigned));
    }

    #[test]
    fn unknown_signature_type_only() {
        assert_eq!(
            verify(b"{\"_SIGNATURE\":{\"new\":\"x\"}}\n", None),
            Err(SignatureError::Unsigned)
        );
    }
}
