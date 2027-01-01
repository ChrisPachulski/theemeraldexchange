//! What the checks found.

use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Fail(String),
    /// Could not be tried here (an empty library, a rate limit).
    Skip(String),
    /// An option of the contract that this server does not offer.
    Absent(String),
}

#[derive(Clone, Debug)]
pub struct Check {
    pub id: &'static str,
    /// The section of CONTRACT.md the check proves.
    pub section: &'static str,
    pub claim: &'static str,
    pub outcome: Outcome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Conforms,
    /// At least one check failed.
    Fails,
    /// Nothing failed, but something could not be tried.
    Unproven,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub checks: Vec<Check>,
}

impl Report {
    pub fn verdict(&self) -> Verdict {
        let any = |f: fn(&Outcome) -> bool| self.checks.iter().any(|c| f(&c.outcome));
        if any(|o| matches!(o, Outcome::Fail(_))) {
            Verdict::Fails
        } else if self.checks.is_empty() || any(|o| matches!(o, Outcome::Skip(_))) {
            Verdict::Unproven
        } else {
            Verdict::Conforms
        }
    }

    pub fn count(&self, f: fn(&Outcome) -> bool) -> usize {
        self.checks.iter().filter(|c| f(&c.outcome)).count()
    }
}

impl fmt::Display for Check {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (word, why) = match &self.outcome {
            Outcome::Pass => ("PASS", None),
            Outcome::Fail(why) => ("FAIL", Some(why)),
            Outcome::Skip(why) => ("SKIP", Some(why)),
            Outcome::Absent(why) => ("n/a ", Some(why)),
        };
        write!(
            f,
            "{word}  {:<5} {:<20} {}",
            self.section, self.id, self.claim
        )?;
        match why {
            Some(why) => write!(f, "\n                                 {why}"),
            None => Ok(()),
        }
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for check in &self.checks {
            writeln!(f, "{check}")?;
        }
        write!(
            f,
            "\n{} passed, {} failed, {} not tried, {} not offered: ",
            self.count(|o| *o == Outcome::Pass),
            self.count(|o| matches!(o, Outcome::Fail(_))),
            self.count(|o| matches!(o, Outcome::Skip(_))),
            self.count(|o| matches!(o, Outcome::Absent(_))),
        )?;
        f.write_str(match self.verdict() {
            Verdict::Conforms => "this server speaks Emerald, level Core",
            Verdict::Fails => "this server does not speak Emerald, level Core",
            Verdict::Unproven => "not proven, because some checks could not be tried",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(outcomes: &[Outcome]) -> Verdict {
        let checks = outcomes
            .iter()
            .map(|o| Check {
                id: "x",
                section: "1",
                claim: "x",
                outcome: o.clone(),
            })
            .collect();
        Report { checks }.verdict()
    }

    #[test]
    fn a_skip_is_not_a_pass_and_a_failure_beats_it() {
        let (fail, skip) = (Outcome::Fail("f".into()), Outcome::Skip("s".into()));
        assert_eq!(report(&[]), Verdict::Unproven);
        assert_eq!(report(&[Outcome::Pass]), Verdict::Conforms);
        let absent = Outcome::Absent("a".into());
        assert_eq!(report(&[Outcome::Pass, absent]), Verdict::Conforms);
        assert_eq!(report(&[Outcome::Pass, skip.clone()]), Verdict::Unproven);
        assert_eq!(report(&[skip, fail, Outcome::Pass]), Verdict::Fails);
    }
}
