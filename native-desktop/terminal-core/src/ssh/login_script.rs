use anyhow::{Context, Result, ensure};
use regex::bytes::Regex;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginStep {
    pub expect: String,
    pub send: String,
    #[serde(default, alias = "isRegex")]
    pub regex: bool,
    #[serde(default)]
    pub optional: bool,
}

const LIMIT: usize = 64 * 1024;

#[derive(Clone)]
struct Step {
    expect: Regex,
    send: Vec<u8>,
    optional: bool,
}

pub(super) fn compile(steps: &[LoginStep]) -> Result<Runner> {
    ensure!(steps.len() <= 64, "Too many SSH login script steps");
    let steps = steps
        .iter()
        .map(|step| {
            ensure!(
                step.expect.len() <= 4096 && step.send.len() <= 4096,
                "SSH login script step is too long"
            );
            let pattern = if step.regex {
                step.expect.clone()
            } else {
                regex::escape(&unescape(&step.expect))
            };
            let expect = regex::bytes::RegexBuilder::new(&pattern)
                .size_limit(256 * 1024)
                .build()
                .context("Invalid SSH login script pattern")?;
            let mut send = unescape(&step.send).into_bytes();
            send.push(b'\n');
            Ok(Step {
                expect,
                send,
                optional: step.optional,
            })
        })
        .collect::<Result<VecDeque<_>>>()?;
    Ok(Runner {
        steps,
        received: Vec::new(),
        start: Instant::now(),
    })
}

#[derive(Clone)]
pub(super) struct Runner {
    steps: VecDeque<Step>,
    received: Vec<u8>,
    start: Instant,
}

impl Runner {
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        if self.steps.is_empty() {
            return Vec::new();
        }
        if self.start.elapsed() > Duration::from_secs(60) {
            self.steps.clear();
            self.received.clear();
            return Vec::new();
        }
        let overflow = self
            .received
            .len()
            .saturating_add(bytes.len())
            .saturating_sub(LIMIT);
        self.received.drain(..overflow.min(self.received.len()));
        self.received
            .extend_from_slice(&bytes[bytes.len().saturating_sub(LIMIT)..]);
        let mut commands = Vec::new();
        while let Some(step) = self.steps.front() {
            if let Some(end) = step
                .expect
                .find(&self.received)
                .map(|matched| matched.end())
            {
                self.received.drain(..end);
                if let Some(step) = self.steps.pop_front() {
                    commands.push(step.send);
                }
            } else if step.optional && !bytes.is_empty() {
                self.steps.pop_front();
            } else {
                break;
            }
        }
        commands
    }
}

fn unescape(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        output.push(if ch == '\\' {
            match chars.next() {
                Some('n') => '\n',
                Some('r') => '\r',
                Some('t') => '\t',
                Some('e') => '\u{1b}',
                Some('a') => '\u{07}',
                Some('b') => '\u{08}',
                Some('f') => '\u{0c}',
                Some('v') => '\u{0b}',
                Some(ch) => ch,
                None => '\\',
            }
        } else {
            ch
        });
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_matches_across_ssh_chunks_and_sends_once() -> Result<()> {
        let mut runner = compile(&[
            LoginStep {
                expect: "".into(),
                send: "hello".into(),
                regex: false,
                optional: false,
            },
            LoginStep {
                expect: "ready [0-9]+>".into(),
                send: "whoami".into(),
                regex: true,
                optional: false,
            },
        ])?;
        assert_eq!(runner.feed(b""), [b"hello\n"]);
        assert!(runner.feed(b"rea").is_empty());
        assert_eq!(runner.feed(b"dy 12>"), [b"whoami\n"]);
        assert!(runner.feed(b"ready 12>").is_empty());
        Ok(())
    }
}
