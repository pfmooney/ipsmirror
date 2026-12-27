// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::collections::HashSet;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use ips_types::ContentHash;

use crate::RepoName;

/// Something whose files and rows are changed together.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Subject {
    /// A package content file, with all its variants.
    File(ContentHash),
    /// The catalog and the manifests of a repository.
    Repo(RepoName),
}

/// What is being changed at the moment.
#[derive(Debug, Default)]
pub(crate) struct Claims {
    /// Only locked to look at or update the set, not during the changes.
    claimed: Mutex<HashSet<Subject>>,
    released: Condvar,
}

/// The right to change some subjects, given back on drop.
#[must_use]
pub(crate) struct Claim<'a> {
    claims: &'a Claims,
    subjects: HashSet<Subject>,
}

impl Claims {
    /// Waits until none of the subjects are claimed, then claims all at once.
    ///
    /// To rule out deadlocks, this must not be called while having a claim.
    pub fn claim(&self, subjects: impl IntoIterator<Item = Subject>) -> Claim<'_> {
        let subjects: HashSet<_> = subjects.into_iter().collect();
        let mut claimed = self
            .released
            .wait_while(self.lock(), |claimed| !claimed.is_disjoint(&subjects))
            .unwrap_or_else(PoisonError::into_inner);
        claimed.extend(subjects.iter().cloned());
        Claim {
            claims: self,
            subjects,
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashSet<Subject>> {
        self.claimed.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let mut claimed = self.claims.lock();
        for subject in &self.subjects {
            claimed.remove(subject);
        }
        drop(claimed);
        self.claims.released.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use super::*;

    fn subject(name: &str) -> Subject {
        Subject::Repo(name.parse().unwrap())
    }

    #[test]
    fn overlapping_batches_exclude_each_other() {
        let claims = Claims::default();
        let in_use = [const { AtomicBool::new(false) }; 3];
        thread::scope(|scope| {
            // The order differs, which must not lead to a deadlock.
            for batch in [[0, 1], [1, 2], [2, 0], [1, 0]] {
                let (claims, in_use) = (&claims, &in_use);
                scope.spawn(move || {
                    for _ in 0..500 {
                        let _claim = claims.claim(batch.map(|i| subject(&i.to_string())));
                        for i in batch {
                            assert!(!in_use[i].swap(true, Ordering::Relaxed));
                        }
                        thread::yield_now();
                        for i in batch {
                            in_use[i].store(false, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        assert!(claims.lock().is_empty());
    }

    #[test]
    fn unrelated_claims_do_not_wait() {
        let claims = Claims::default();
        let _a = claims.claim([subject("a"), subject("a")]);
        let _b = claims.claim([subject("b")]);
    }

    #[test]
    fn released_by_a_panic() {
        let claims = Claims::default();
        thread::scope(|scope| {
            let panicking = scope.spawn(|| {
                let _claim = claims.claim([subject("a")]);
                panic!("on purpose");
            });
            assert!(panicking.join().is_err());
        });
        let _claim = claims.claim([subject("a")]);
    }
}
