// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fmt;
use std::str::FromStr;

use sha1::Sha1;
use sha2::{Digest as _, Sha256, Sha512_256};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HashError {
    #[error("invalid hash {0:?}")]
    Value(String),
    #[error("unknown hash algorithm {0:?}")]
    Algorithm(String),
    #[error("{value} has the wrong length for {algorithm}")]
    Length {
        algorithm: HashAlgorithm,
        value: ContentHash,
    },
}

/// A hash in lowercase hex, as used to name package contents.
///
/// The algorithm is not known from the value alone. Historically it is SHA-1
/// of the uncompressed content, but any value as long as a SHA-1, SHA-256,
/// SHA-384 or SHA-512 hash is accepted. Uppercase digits are not, so that a
/// hash has only one spelling. A value is thus always safe as a file name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ContentHash(String);

impl ContentHash {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for ContentHash {
    type Err = HashError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let valid = matches!(s.len(), 40 | 64 | 96 | 128)
            && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if valid {
            Ok(Self(s.to_owned()))
        } else {
            Err(HashError::Value(s.to_owned()))
        }
    }
}

impl fmt::Display for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HashAlgorithm {
    Sha1,
    Sha256,
    /// SHA-512/256, which is not the same as a truncated SHA-512.
    Sha512t256,
}

impl HashAlgorithm {
    fn hex_len(self) -> usize {
        match self {
            Self::Sha1 => 40,
            Self::Sha256 | Self::Sha512t256 => 64,
        }
    }
}

impl FromStr for HashAlgorithm {
    type Err = HashError;

    /// Parses the names used in manifests, and `sha-1` as used in catalogs.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "sha1" | "sha-1" => Ok(Self::Sha1),
            "sha256" => Ok(Self::Sha256),
            "sha512t_256" => Ok(Self::Sha512t256),
            _ => Err(HashError::Algorithm(s.to_owned())),
        }
    }
}

impl fmt::Display for HashAlgorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
            Self::Sha512t256 => "sha512t_256",
        })
    }
}

/// A hash together with the algorithm that produced it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Digest {
    algorithm: HashAlgorithm,
    value: ContentHash,
}

impl Digest {
    pub fn new(algorithm: HashAlgorithm, value: ContentHash) -> Result<Self, HashError> {
        if value.0.len() == algorithm.hex_len() {
            Ok(Self { algorithm, value })
        } else {
            Err(HashError::Length { algorithm, value })
        }
    }

    pub fn algorithm(&self) -> HashAlgorithm {
        self.algorithm
    }

    pub fn value(&self) -> &ContentHash {
        &self.value
    }
}

/// Formats as `algorithm:value`.
impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.algorithm, self.value)
    }
}

/// Incrementally computes a [`Digest`], to verify data as it is streamed.
#[derive(Debug, Clone)]
pub struct Hasher(State);

#[derive(Debug, Clone)]
enum State {
    Sha1(Sha1),
    Sha256(Sha256),
    Sha512t256(Sha512_256),
}

impl Hasher {
    pub fn new(algorithm: HashAlgorithm) -> Self {
        Self(match algorithm {
            HashAlgorithm::Sha1 => State::Sha1(Sha1::new()),
            HashAlgorithm::Sha256 => State::Sha256(Sha256::new()),
            HashAlgorithm::Sha512t256 => State::Sha512t256(Sha512_256::new()),
        })
    }

    pub fn update(&mut self, data: &[u8]) {
        match &mut self.0 {
            State::Sha1(h) => h.update(data),
            State::Sha256(h) => h.update(data),
            State::Sha512t256(h) => h.update(data),
        }
    }

    pub fn finish(self) -> Digest {
        let (algorithm, value) = match self.0 {
            State::Sha1(h) => (HashAlgorithm::Sha1, format!("{:x}", h.finalize())),
            State::Sha256(h) => (HashAlgorithm::Sha256, format!("{:x}", h.finalize())),
            State::Sha512t256(h) => (HashAlgorithm::Sha512t256, format!("{:x}", h.finalize())),
        };
        Digest {
            algorithm,
            value: ContentHash(value),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_digests_of_abc() {
        for (algorithm, expected) in [
            (
                HashAlgorithm::Sha1,
                "sha1:a9993e364706816aba3e25717850c26c9cd0d89d",
            ),
            (
                HashAlgorithm::Sha256,
                "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                HashAlgorithm::Sha512t256,
                "sha512t_256:53048e2681941ef99b2e29b76b4c7dabe4c2d0c634fc6d46e0e2f13107e7af23",
            ),
        ] {
            let mut hasher = Hasher::new(algorithm);
            hasher.update(b"a");
            hasher.update(b"bc");
            assert_eq!(hasher.finish().to_string(), expected);
        }
    }

    #[test]
    fn content_hash_rejects_invalid() {
        let valid = "a9993e364706816aba3e25717850c26c9cd0d89d";
        assert_eq!(valid.parse::<ContentHash>().unwrap().as_str(), valid);

        for s in [
            "",
            "..",
            "NOHASH",
            &valid[1..],
            &valid.to_uppercase(),
            &valid.replacen("a9", "..", 1),
            &valid.replacen("a9", "a/", 1),
            &valid.replacen("a9", "\u{e9}", 1),
            &format!("{valid}\n"),
        ] {
            assert!(s.parse::<ContentHash>().is_err(), "{s:?}");
        }
    }

    #[test]
    fn digest_checks_length() {
        let sha1: ContentHash = "a9993e364706816aba3e25717850c26c9cd0d89d".parse().unwrap();
        let sha2: ContentHash = "a".repeat(64).parse().unwrap();
        let sha384: ContentHash = "b".repeat(96).parse().unwrap();
        let sha512: ContentHash = "c".repeat(128).parse().unwrap();
        assert_eq!(sha384.as_str().len(), 96);
        assert_eq!(sha512.as_str().len(), 128);

        assert!(Digest::new(HashAlgorithm::Sha1, sha1.clone()).is_ok());
        assert!(Digest::new(HashAlgorithm::Sha256, sha1).is_err());
        assert!(Digest::new(HashAlgorithm::Sha256, sha2.clone()).is_ok());
        assert!(Digest::new(HashAlgorithm::Sha512t256, sha2).is_ok());
        assert!(Digest::new(HashAlgorithm::Sha512t256, sha384).is_err());
    }

    #[test]
    fn algorithm_names() {
        for name in ["sha1", "sha256", "sha512t_256"] {
            assert_eq!(name.parse::<HashAlgorithm>().unwrap().to_string(), name);
        }
        assert_eq!("sha-1".parse(), Ok(HashAlgorithm::Sha1));
        assert!("md5".parse::<HashAlgorithm>().is_err());
    }
}
