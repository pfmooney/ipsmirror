// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::error::Error;
use std::fmt;
use std::iter::successors;

/// Shows an error with all its causes on one line. For logs, as most formats
/// would drop the causes.
pub struct WithCauses<'a>(pub &'a (dyn Error + 'static));

impl fmt::Display for WithCauses<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)?;
        successors(self.0.source(), |&error| error.source())
            .try_for_each(|cause| write!(f, ": {cause}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Fmri;

    #[test]
    fn shows_each_cause_once() {
        let error = "pkg:/name@x".parse::<Fmri>().unwrap_err();
        let cause = error.source().unwrap();
        assert_eq!(WithCauses(&error).to_string(), format!("{error}: {cause}"));
    }
}
