// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use ips_types::{ContentHash, Digest, HashAlgorithm, HashError};

use crate::Action;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PayloadError {
    #[error(transparent)]
    Hash(#[from] HashError),
    #[error("invalid value {value:?} for {key}")]
    Size { key: &'static str, value: String },
    #[error("{0} does not have one entry per certificate")]
    ChainLength(String),
}

/// A file referenced by a manifest.
///
/// Repositories transfer files gzip-compressed. As not all hashes and sizes
/// are always given, the caller must check `compressed` for what it can verify.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Payload {
    /// The name to request the file by.
    pub name: ContentHash,
    /// Known hashes of the file as transferred. May contain multiple entries
    /// for the same algorithm (including duplicates or conflicting values).
    pub compressed: Vec<Digest>,
    /// Known hashes of the file after decompression. May contain multiple
    /// entries for the same algorithm (including duplicates or conflicting
    /// values).
    pub uncompressed: Vec<Digest>,
    /// Size after decompression.
    pub size: Option<u64>,
    /// Size as transferred.
    pub compressed_size: Option<u64>,
}

const SHA2: [HashAlgorithm; 2] = [HashAlgorithm::Sha256, HashAlgorithm::Sha512t256];

pub(crate) fn payloads(action: &Action) -> Vec<Result<Payload, PayloadError>> {
    let has_content = matches!(action.kind(), "file" | "license" | "signature");
    let content = has_content
        .then(|| name(action))
        .flatten()
        .map(|name| content(action, name));
    let chain = if action.kind() == "signature" {
        match chain(action) {
            Ok(chain) => chain.into_iter().map(Ok).collect(),
            Err(error) => vec![Err(error)],
        }
    } else {
        Vec::new()
    };
    content.into_iter().chain(chain).collect()
}

/// The name of the content. Without a legacy hash, clients request it by its
/// SHA-256 or else SHA-512/256 hash, but only as given by `pkg.content-hash`.
fn name<'a>(action: &'a Action) -> Option<&'a str> {
    action.hash().or_else(|| {
        SHA2.iter().find_map(|algorithm| {
            let prefix = format!("file:{algorithm}:");
            action
                .values("pkg.content-hash")
                .find_map(|value| value.strip_prefix(&prefix))
        })
    })
}

fn content(action: &Action, name: &str) -> Result<Payload, PayloadError> {
    let name: ContentHash = name.parse()?;
    let mut uncompressed: Vec<_> = name_digest(&name).into_iter().collect();
    let mut compressed = Vec::new();

    for value in action.values("chash") {
        compressed.push(digest(HashAlgorithm::Sha1, value)?);
    }
    for algorithm in SHA2 {
        for value in action.values(&format!("pkg.hash.{algorithm}")) {
            uncompressed.push(digest(algorithm, value)?);
        }
        for value in action.values(&format!("pkg.chash.{algorithm}")) {
            compressed.push(digest(algorithm, value)?);
        }
    }
    // Values look like `gzip:sha256:<hash>`. Other methods than these two only
    // cover parts of a file, and new algorithms may be added.
    for value in action.values("pkg.content-hash") {
        let mut fields = value.splitn(3, ':');
        let (Some(method), Some(algorithm), Some(value)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let digests = match method {
            "file" => &mut uncompressed,
            "gzip" => &mut compressed,
            _ => continue,
        };
        let algorithm = match algorithm {
            "sha256" => HashAlgorithm::Sha256,
            "sha512t_256" => HashAlgorithm::Sha512t256,
            _ => continue,
        };
        digests.push(digest(algorithm, value)?);
    }

    Ok(Payload {
        name,
        compressed,
        uncompressed,
        size: action
            .value("pkg.size")
            .map(|v| size("pkg.size", v))
            .transpose()?,
        compressed_size: action
            .value("pkg.csize")
            .map(|v| size("pkg.csize", v))
            .transpose()?,
    })
}

/// The chain attributes are parallel lists, separated by spaces.
fn chain(action: &Action) -> Result<Vec<Payload>, PayloadError> {
    // Unlike for other files, clients only look at the strongest type of SHA-2
    // that they support.
    let Some(names) = ["chain", "pkg.chain.sha512t_256", "pkg.chain.sha256"]
        .iter()
        .find_map(|key| action.value(key))
    else {
        return Ok(Vec::new());
    };
    let mut payloads = names
        .split_whitespace()
        .map(|name| {
            let name: ContentHash = name.parse()?;
            Ok(Payload {
                uncompressed: name_digest(&name).into_iter().collect(),
                name,
                compressed: Vec::new(),
                size: None,
                compressed_size: None,
            })
        })
        .collect::<Result<Vec<_>, PayloadError>>()?;

    let count = payloads.len();
    let list = |key: &str| chain_list(action, key, count);
    for (payload, value) in payloads.iter_mut().zip(list("chain.chashes")?) {
        payload.compressed.push(digest(HashAlgorithm::Sha1, value)?);
    }
    for algorithm in SHA2 {
        let hashes = list(&format!("pkg.chain.{algorithm}"))?;
        for (payload, value) in payloads.iter_mut().zip(hashes) {
            payload.uncompressed.push(digest(algorithm, value)?);
        }
        let hashes = list(&format!("pkg.chain.chashes.{algorithm}"))?;
        for (payload, value) in payloads.iter_mut().zip(hashes) {
            payload.compressed.push(digest(algorithm, value)?);
        }
    }
    for (payload, value) in payloads.iter_mut().zip(list("chain.sizes")?) {
        payload.size = Some(size("chain.sizes", value)?);
    }
    for (payload, value) in payloads.iter_mut().zip(list("chain.csizes")?) {
        payload.compressed_size = Some(size("chain.csizes", value)?);
    }
    Ok(payloads)
}

/// The entries of a chain attribute, or none if it is missing.
fn chain_list<'a>(
    action: &'a Action,
    key: &str,
    count: usize,
) -> Result<Vec<&'a str>, PayloadError> {
    let Some(list) = action.value(key) else {
        return Ok(Vec::new());
    };
    let list: Vec<_> = list.split_whitespace().collect();
    if list.len() != count {
        return Err(PayloadError::ChainLength(key.to_owned()));
    }
    Ok(list)
}

/// Names as long as a SHA-1 hash are the SHA-1 of the uncompressed file. For
/// longer ones the algorithm is ambiguous.
fn name_digest(name: &ContentHash) -> Option<Digest> {
    Digest::new(HashAlgorithm::Sha1, name.clone()).ok()
}

fn digest(algorithm: HashAlgorithm, value: &str) -> Result<Digest, HashError> {
    Digest::new(algorithm, value.parse()?)
}

fn size(key: &'static str, value: &str) -> Result<u64, PayloadError> {
    if !value.is_empty()
        && value.bytes().all(|b| b.is_ascii_digit())
        && let Ok(size) = value.parse()
    {
        return Ok(size);
    }
    Err(PayloadError::Size {
        key,
        value: value.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(line: &str) -> Vec<Result<Payload, PayloadError>> {
        payloads(&Action::parse(line).unwrap())
    }

    fn strings(digests: &[Digest]) -> Vec<String> {
        digests.iter().map(Digest::to_string).collect()
    }

    fn hex(digit: char, len: usize) -> String {
        std::iter::repeat_n(digit, len).collect()
    }

    #[test]
    fn all_hash_forms() {
        let (name, chash) = (hex('a', 40), hex('b', 40));
        let (c, d, e, f) = (hex('c', 64), hex('d', 64), hex('e', 64), hex('f', 64));
        let payloads = all(&format!(
            "file {name} chash={chash} path=x pkg.size=20 pkg.csize=10 \
             pkg.content-hash=file:sha256:{c} pkg.content-hash=gzip:sha512t_256:{d} \
             pkg.content-hash=gelf:sha512t_256:{c} pkg.content-hash=gzip:sha9:1234 \
             pkg.hash.sha256={e} pkg.chash.sha256={f}"
        ));
        let [Ok(p)] = &payloads[..] else {
            panic!("{payloads:?}")
        };
        assert_eq!(p.name.as_str(), name);
        assert_eq!(
            strings(&p.uncompressed),
            [
                format!("sha1:{name}"),
                format!("sha256:{e}"),
                format!("sha256:{c}")
            ]
        );
        assert_eq!(
            strings(&p.compressed),
            [
                format!("sha1:{chash}"),
                format!("sha256:{f}"),
                format!("sha512t_256:{d}")
            ]
        );
        assert_eq!((p.size, p.compressed_size), (Some(20), Some(10)));
    }

    #[test]
    fn name_from_content_hash() {
        let [a, b, c, d] = ['a', 'b', 'c', 'd'].map(|c| hex(c, 64));
        let both = all(&format!(
            "file path=x pkg.content-hash=gzip:sha256:{a} \
             pkg.content-hash=file:sha512t_256:{b} pkg.content-hash=file:sha256:{c} \
             pkg.hash.sha256={c}"
        ));
        let [Ok(p)] = &both[..] else {
            panic!("{both:?}")
        };
        assert_eq!(p.name.as_str(), c);
        assert_eq!(strings(&p.compressed), [format!("sha256:{a}")]);
        assert_eq!(
            strings(&p.uncompressed),
            [
                format!("sha256:{c}"),
                format!("sha512t_256:{b}"),
                format!("sha256:{c}")
            ]
        );

        let one = all(&format!(
            "license license=x pkg.hash.sha256={d} pkg.content-hash=file:sha512t_256:{b}"
        ));
        let [Ok(p)] = &one[..] else { panic!("{one:?}") };
        assert_eq!(p.name.as_str(), b);

        let unnamed = format!(
            "file path=x pkg.hash.sha256={d} pkg.content-hash=gzip:sha256:{a} \
             pkg.content-hash=gelf:sha256:{c}"
        );
        assert!(all(&unnamed).is_empty());
    }

    #[test]
    fn signature_with_chain() {
        let hashes: Vec<_> = ['1', '2', '3', '4', '5'].map(|c| hex(c, 40)).into();
        let (g, h) = (hex('6', 64), hex('7', 64));
        let line = format!(
            "signature {} algorithm=rsa-sha256 value=00 version=0 \
             chain=\"{} {}\" chain.chashes=\"{} {}\" chain.sizes=\"10 20\" \
             chain.csizes=\"5 6\" pkg.chain.chashes.sha512t_256=\"{g} {h}\"",
            hashes[0], hashes[1], hashes[2], hashes[3], hashes[4],
        );
        let payloads: Vec<_> = all(&line).into_iter().map(Result::unwrap).collect();
        let names: Vec<_> = payloads.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, hashes[..3]);

        let last = &payloads[2];
        assert_eq!(
            strings(&last.compressed),
            [format!("sha1:{}", hashes[4]), format!("sha512t_256:{h}")]
        );
        assert_eq!((last.size, last.compressed_size), (Some(20), Some(6)));
    }

    #[test]
    fn chain_without_certificate_or_sha1() {
        let name = hex('a', 64);
        let payloads = all(&format!(
            "signature algorithm=sha256 value=00 pkg.chain.sha256={name}"
        ));
        let [Ok(p)] = &payloads[..] else {
            panic!("{payloads:?}")
        };
        assert_eq!(p.name.as_str(), name);
        assert_eq!(strings(&p.uncompressed), [format!("sha256:{name}")]);

        let preferred = hex('b', 64);
        let payloads = all(&format!(
            "signature algorithm=sha256 value=00 pkg.chain.sha256={name} \
             pkg.chain.sha512t_256={preferred}"
        ));
        let [Ok(p)] = &payloads[..] else {
            panic!("{payloads:?}")
        };
        assert_eq!(p.name.as_str(), preferred);
    }

    #[test]
    fn no_payload() {
        let name = hex('a', 40);
        let sha2 = hex('b', 64);
        assert!(all("dir path=usr").is_empty());
        assert!(all("signature algorithm=sha256 value=00 chain=\"\"").is_empty());
        assert!(all("set chain=something").is_empty());
        assert!(all(&format!("set chain={name}")).is_empty());
        assert!(all(&format!("set pkg.content-hash=file:sha256:{sha2}")).is_empty());
        assert!(all(&format!("dir path=usr chain={name}")).is_empty());
    }

    #[test]
    fn duplicate_chash_and_sha1_content_hash() {
        let (name, c1, c2) = (hex('a', 40), hex('b', 40), hex('c', 40));
        let payloads = all(&format!(
            "file {name} chash={c1} chash={c2} path=x pkg.content-hash=file:sha-1:{c1}"
        ));
        let [Ok(p)] = &payloads[..] else {
            panic!("{payloads:?}")
        };
        assert_eq!(
            strings(&p.compressed),
            [format!("sha1:{c1}"), format!("sha1:{c2}")]
        );
        // `pkg.content-hash` only defines SHA-2 algorithms, not `sha-1`.
        assert_eq!(strings(&p.uncompressed), [format!("sha1:{name}")]);
    }

    #[test]
    fn errors() {
        let name = hex('a', 40);
        assert!(matches!(
            all("file NOHASH path=x")[..],
            [Err(PayloadError::Hash(_))]
        ));
        assert!(matches!(
            all("file ../../etc/passwd path=x")[..],
            [Err(PayloadError::Hash(_))]
        ));
        assert!(matches!(
            all(&format!("file {name} pkg.size=-1"))[..],
            [Err(PayloadError::Size { .. })]
        ));
        assert!(matches!(
            all(&format!("file {name} pkg.size=+10"))[..],
            [Err(PayloadError::Size { .. })]
        ));
        assert!(matches!(
            all(&format!("file {name} pkg.size=18446744073709551616"))[..],
            [Err(PayloadError::Size { .. })]
        ));
        assert!(matches!(
            all(&format!("file {name} pkg.content-hash=gzip:sha256:{name}"))[..],
            [Err(PayloadError::Hash(HashError::Length { .. }))]
        ));
        assert!(matches!(
            all(&format!(
                "signature {name} chain={name} chain.sizes=\"1 2\""
            ))[..],
            [Ok(_), Err(PayloadError::ChainLength(_))]
        ));
    }
}
