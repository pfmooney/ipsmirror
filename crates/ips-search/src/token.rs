// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::borrow::Cow;

use ips_manifest::Action;
use ips_types::Fmri;

/// Something that an action can be found by.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Token<'a> {
    pub key: &'a str,
    pub text: Cow<'a, str>,
    /// What is shown as the match.
    pub value: &'a str,
}

/// Limits by how many of the last parts of its name a package is found, as each
/// of them is stored separately.
const MAX_NAME_ENDS: usize = 32;

const DEPENDENCY_TYPES: [&str; 10] = [
    "conditional",
    "exclude",
    "group",
    "group-any",
    "incorporate",
    "optional",
    "origin",
    "parent",
    "require",
    "require-any",
];

/// The tokens of an action, the same as in the index of the original depot.
///
/// Where the depot would ignore an action or fail, because it lacks something
/// or has it twice, this returns whatever is there.
pub(crate) fn tokens<'a>(action: &'a Action) -> Vec<Token<'a>> {
    let mut tokens = Tokens(Vec::new());
    match action.kind() {
        "set" => tokens.add_attribute(action),
        "file" => {
            if let Some(hash) = action.hash() {
                tokens.add("content", hash, hash);
                tokens.add("hash", hash, "hash");
            }
            tokens.add_paths(action);
            tokens.add_all(action, "pkg.content-hash", "pkg.content-hash");
        }
        "dir" => tokens.add_paths(action),
        "link" | "hardlink" => {
            tokens.add_paths(action);
            if action.value("mediator").is_some() {
                for (key, value) in action.attrs().filter(|(k, _)| k.starts_with("mediator")) {
                    tokens.add(key, value, key);
                }
            }
        }
        "depend" => tokens.add_dependencies(action),
        "driver" => {
            tokens.add_all(action, "name", "driver_name");
            tokens.add_all(action, "alias", "alias");
        }
        "legacy" => {
            tokens.add_all(action, "pkg", "legacy_pkg");
            tokens.add_all(action, "pkg", "pkg");
        }
        "license" => {
            tokens.add_all(action, "license", "license");
            if let Some(hash) = action.hash() {
                tokens.add("hash", hash, "hash");
                tokens.add("content", hash, "content");
            }
            tokens.add_all(action, "pkg.content-hash", "pkg.content-hash");
        }
        "signature" => {
            if let Some(hash) = action.hash() {
                tokens.add("certificate", hash, hash);
            }
            for algorithm in action.values("algorithm") {
                tokens.add("algorithm", algorithm, algorithm);
            }
            for signature in action.values("value") {
                tokens.add("signature", signature, signature);
            }
            tokens.add_all(action, "pkg.content-hash", "pkg.content-hash");
        }
        "user" => tokens.add_all(action, "username", "name"),
        "group" => tokens.add_all(action, "groupname", "name"),
        _ => {}
    }
    tokens.0
}

struct Tokens<'a>(Vec<Token<'a>>);

impl<'a> Tokens<'a> {
    fn add(&mut self, key: &'a str, text: impl Into<Cow<'a, str>>, value: &'a str) {
        let text = text.into();
        if !text.is_empty() {
            self.0.push(Token { key, text, value });
        }
    }

    /// Adds all values of an attribute. The match is shown as `key`.
    fn add_all(&mut self, action: &'a Action, attribute: &str, key: &'a str) {
        for value in action.values(attribute) {
            self.add(key, value, key);
        }
    }

    fn add_paths(&mut self, action: &'a Action) {
        for path in action.values("path") {
            let name = path.trim_end_matches('/').rsplit('/').next();
            self.add("basename", name.unwrap_or_default(), "basename");
            let absolute = format!("/{}", path.trim_start_matches('/'));
            self.add("path", absolute, "path");
        }
    }

    fn add_dependencies(&mut self, action: &'a Action) {
        let Some(kind) = action
            .value("type")
            .filter(|t| DEPENDENCY_TYPES.contains(t))
        else {
            return;
        };
        for fmri in action.values("fmri") {
            let name = without_publisher(fmri);
            self.add(kind, name, kind);
            if let Some((stem, _)) = name.split_once('@') {
                self.add(kind, stem, kind);
            }
        }
    }

    fn add_attribute(&mut self, action: &'a Action) {
        let Some((name, values)) = action.as_attribute() else {
            return;
        };
        let values: Vec<_> = values.collect();
        if let ("fmri" | "pkg.fmri", [value]) = (name, values.as_slice())
            && let Ok(fmri) = value.parse()
        {
            return self.add_fmri(name, value, &fmri);
        }
        for value in values {
            if name == "info.classification" {
                let category = value
                    .split_once(':')
                    .map_or(value, |(_, category)| category);
                self.add(name, category, category);
                for word in category.split('/').flat_map(str::split_whitespace) {
                    self.add(name, word, category);
                }
            } else if value.contains(' ') {
                for word in value.split_whitespace() {
                    self.add(name, word, value);
                }
            } else {
                self.add(name, value, value);
            }
        }
    }

    fn add_fmri(&mut self, key: &'a str, text: &'a str, fmri: &Fmri) {
        let name = text.split_once('@').map_or(text, |(name, _)| name);
        let name = name.strip_prefix("pkg:").unwrap_or(name);
        let name = name.trim_start_matches('/');
        let stem = match (fmri.publisher(), name.split_once('/')) {
            (Some(_), Some((_, stem))) => stem,
            _ => name,
        };
        // A package is also found by the last parts of its name.
        let ends = stem.rmatch_indices('/').map(|(i, _)| &stem[i + 1..]);
        for end in ends.take(MAX_NAME_ENDS).chain([stem, name]) {
            self.add(key, end, name);
        }
        if let Some(version) = fmri.version() {
            self.add(key, version.release().to_string(), name);
            self.add(key, version.build_release().to_string(), name);
            if let Some(timestamp) = version.timestamp() {
                self.add(key, timestamp.to_string(), name);
            }
        }
    }
}

/// Removes `pkg:/`, `pkg:///` or `pkg://publisher/` from an FMRI, which may be
/// incomplete.
fn without_publisher(fmri: &str) -> &str {
    let Some(path) = fmri.strip_prefix("pkg:/") else {
        return fmri;
    };
    path.strip_prefix('/')
        .and_then(|path| path.split_once('/'))
        .map_or(path, |(_, name)| name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_action_types() {
        const HASHES: &str = "chash=c pkg.content-hash=file:x:1 pkg.content-hash=gzip:x:2";
        for (action, expected) in [
            (
                format!("file abc {HASHES} path=usr/bin/x mode=0555"),
                "content=abc(abc) hash=abc basename=x path=/usr/bin/x \
                 pkg.content-hash=file:x:1 pkg.content-hash=gzip:x:2",
            ),
            (
                "dir path=/usr/lib/ mode=0755".into(),
                "basename=lib path=/usr/lib/",
            ),
            ("link path=a/b target=c".into(), "basename=b path=/a/b"),
            (
                "hardlink path=a target=c mediator=m mediator-version=1".into(),
                "basename=a path=/a mediator=m mediator-version=1",
            ),
            (
                "link path=a target=c mediator-version=1".into(),
                "basename=a path=/a",
            ),
            (
                "depend type=require-any fmri=pkg:/a/b@1.0 fmri=c fmri=pkg:///d fmri=pkg://p/e@2"
                    .into(),
                "require-any=a/b@1.0 require-any=a/b require-any=c require-any=d \
                 require-any=e@2 require-any=e",
            ),
            ("depend type=future fmri=a".into(), ""),
            ("depend fmri=a".into(), ""),
            (
                "driver name=e1000g alias=pci1 alias=pci2 perms=x".into(),
                "driver_name=e1000g alias=pci1 alias=pci2",
            ),
            (
                "legacy pkg=SUNWx name=y".into(),
                "legacy_pkg=SUNWx pkg=SUNWx",
            ),
            (
                format!("license abc {HASHES} license=MIT"),
                "license=MIT hash=abc content=abc \
                 pkg.content-hash=file:x:1 pkg.content-hash=gzip:x:2",
            ),
            (
                "signature abc algorithm=rsa value=12 pkg.content-hash=gzip:x:2".into(),
                "certificate=abc(abc) algorithm=rsa(rsa) signature=12(12) \
                 pkg.content-hash=gzip:x:2",
            ),
            (
                "signature algorithm=rsa value=12".into(),
                "algorithm=rsa(rsa) signature=12(12)",
            ),
            ("user username=u group=g".into(), "name=u"),
            ("group groupname=g".into(), "name=g"),
            ("future abc path=x".into(), ""),
            ("unknown path=x".into(), ""),
        ] {
            assert_eq!(list(&action), expected, "{action}");
        }
    }

    #[test]
    fn package_attributes() {
        for (action, expected) in [
            ("set name=a value=b value=c", "a=b(b) a=c(c)"),
            ("set a=b a=c", "a=b(b) a=c(c)"),
            ("set name=a value='b  c'", "a=b(b  c) a=c(b  c)"),
            ("set name=a value=''", ""),
            ("set name=a other=b", ""),
            (
                "set name=info.classification value='org:x:A B/C' value=D",
                "info.classification=x:A B/C(x:A B/C) info.classification=x:A(x:A B/C) \
                 info.classification=B(x:A B/C) info.classification=C(x:A B/C) \
                 info.classification=D(D) info.classification=D(D)",
            ),
            (
                "set name=pkg.fmri value=pkg://p/a/b@1.0-2:20261022T123735Z",
                "pkg.fmri=b(p/a/b) pkg.fmri=a/b(p/a/b) pkg.fmri=p/a/b(p/a/b) \
                 pkg.fmri=1.0(p/a/b) pkg.fmri=5.11(p/a/b) pkg.fmri=20261022T123735Z(p/a/b)",
            ),
            ("set fmri=a", "fmri=a(a) fmri=a(a)"),
            ("set fmri=a@x", "fmri=a@x(a@x)"),
            ("set fmri=a fmri=b", "fmri=a(a) fmri=b(b)"),
        ] {
            assert_eq!(list(action), expected, "{action}");
        }
    }

    #[test]
    fn deep_package_name() {
        let stem = "a/".repeat(1000) + "b";
        let action = format!("set name=pkg.fmri value={stem}");
        let action = Action::parse(&action).unwrap();
        let tokens = tokens(&action);
        assert_eq!(tokens.len(), MAX_NAME_ENDS + 2);
        assert!(tokens.iter().any(|token| token.text == stem));
    }

    /// Lists tokens as `key=text(value)`, without the value if it is the key.
    fn list(action: &str) -> String {
        let action = Action::parse(action).unwrap();
        let tokens = tokens(&action);
        let tokens = tokens.iter().map(|Token { key, text, value }| {
            if key == value {
                format!("{key}={text}")
            } else {
                format!("{key}={text}({value})")
            }
        });
        tokens.collect::<Vec<_>>().join(" ")
    }
}
