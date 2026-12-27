// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::collections::{HashSet, VecDeque};
use std::sync::{Condvar, Mutex, MutexGuard};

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

#[derive(Debug, Default)]
struct State {
    claimed: HashSet<Subject>,
    /// Waiting claim batches in arrival order, preventing starvation of large
    /// batches by steady streams of overlapping single-subject claims.
    waiting: VecDeque<(u64, HashSet<Subject>)>,
    next_ticket: u64,
}

/// What is being changed at the moment.
#[derive(Debug, Default)]
pub(crate) struct Claims {
    /// Only locked to look at or update the set, not during the changes.
    state: Mutex<State>,
    released: Condvar,
}

/// The right to change some subjects, given back on drop.
#[must_use]
pub(crate) struct Claim<'a> {
    claims: &'a Claims,
    subjects: HashSet<Subject>,
}

impl Claims {
    /// Waits until none of the subjects are claimed (or queued by an earlier
    /// conflicting waiter), then claims all at once.
    ///
    /// To rule out deadlocks, this must not be called while having a claim.
    pub fn claim(&self, subjects: impl IntoIterator<Item = Subject>) -> Claim<'_> {
        let subjects: HashSet<_> = subjects.into_iter().collect();
        let mut state = self.lock();
        if !can_claim(&state, None, &subjects) {
            let ticket = state.next_ticket;
            state.next_ticket += 1;
            state.waiting.push_back((ticket, subjects.clone()));
            state = self
                .released
                .wait_while(state, |state| !can_claim(state, Some(ticket), &subjects))
                .expect("no panics while locked");
            state.waiting.retain(|(t, _)| *t != ticket);
        }
        state.claimed.extend(subjects.iter().cloned());
        Claim {
            claims: self,
            subjects,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("no panics while locked")
    }
}

fn can_claim(state: &State, ticket: Option<u64>, subjects: &HashSet<Subject>) -> bool {
    state.claimed.is_disjoint(subjects)
        && !state.waiting.iter().any(|(other, queued)| {
            ticket.is_none_or(|mine| *other < mine) && !queued.is_disjoint(subjects)
        })
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let mut state = self.claims.lock();
        for subject in &self.subjects {
            state.claimed.remove(subject);
        }
        drop(state);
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
        assert!(claims.lock().claimed.is_empty());
        assert!(claims.lock().waiting.is_empty());
    }

    #[test]
    fn later_claims_do_not_overtake() {
        let claims = Claims::default();
        let order = Mutex::new(Vec::new());
        let is_waiting = |count| claims.lock().waiting.len() == count;
        thread::scope(|scope| {
            let first = claims.claim([subject("a")]);
            scope.spawn(|| {
                let _claim = claims.claim([subject("a"), subject("b")]);
                order.lock().unwrap().push("batch");
            });
            while !is_waiting(1) {
                thread::yield_now();
            }
            scope.spawn(|| {
                let _claim = claims.claim([subject("b")]);
                order.lock().unwrap().push("single");
            });
            while !is_waiting(2) && order.lock().unwrap().is_empty() {
                thread::yield_now();
            }
            drop(first);
        });
        assert_eq!(*order.lock().unwrap(), ["batch", "single"]);
    }

    #[test]
    fn unrelated_claims_do_not_wait() {
        let claims = Claims::default();
        let _a = claims.claim([subject("a"), subject("a")]);
        let _b = claims.claim([subject("b")]);
    }
}
