//! Random choices for tests that play many orders of events.
//!
//! A test draws every choice from a [`Tape`]. `proptest` writes the tape from a
//! fixed seed. When a rule breaks, it shortens the tape and shows the smallest one
//! that still breaks the rule. Every simulation uses 0 for the plain choice, so a
//! short tape means a simple story.
//!
//! `NANOBOOK_RANDOM_CASES` sets the number of sequences, and
//! `NANOBOOK_RANDOM_SEED` another seed.

use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::collection::vec;
use proptest::prelude::any;
use proptest::test_runner::{Config, RngAlgorithm, TestCaseError, TestError, TestRng, TestRunner};

#[derive(Debug, Default)]
pub(crate) struct Tape {
    choices: Vec<u8>,
    next: usize,
}

impl Tape {
    fn new(choices: Vec<u8>) -> Self {
        Self { choices, next: 0 }
    }

    /// A number below `limit`. 0 after the end of the tape.
    pub(crate) fn below(&mut self, limit: usize) -> usize {
        let choice = self.choices.get(self.next).copied().unwrap_or(0);
        self.next += 1;
        usize::from(choice) % limit
    }

    /// True in one of `n` cases, and never after the end of the tape.
    pub(crate) fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == n - 1
    }

    /// True while there are choices left.
    #[allow(dead_code, reason = "not every simulation needs it")]
    pub(crate) fn is_running(&self) -> bool {
        self.next < self.choices.len()
    }
}

fn number_from<T: FromStr>(variable: &str) -> Option<T> {
    let text = std::env::var(variable).ok()?;
    let number = text.parse().ok();
    Some(number.unwrap_or_else(|| panic!("{variable}={text} is not a number in range")))
}

/// Play `cases` sequences. `play` returns the story of the sequence and the rule
/// that it broke, if any. Each `worker` gets its own sequences.
pub(crate) fn play_all(
    worker: u8,
    cases: u32,
    length: usize,
    play: impl Fn(&mut Tape) -> Result<(), String>,
) {
    let cases = number_from("NANOBOOK_RANDOM_CASES").unwrap_or(cases);
    let mut seed = [7_u8; 32];
    if let Some(number) = number_from::<u64>("NANOBOOK_RANDOM_SEED") {
        seed[..8].copy_from_slice(&number.to_le_bytes());
    }
    seed[31] = worker;
    let config = Config {
        cases,
        failure_persistence: None,
        max_shrink_iters: 20_000,
        max_shrink_time: 30_000,
        ..Config::default()
    };
    let mut runner =
        TestRunner::new_with_rng(config, TestRng::from_seed(RngAlgorithm::ChaCha, &seed));
    let played = AtomicU64::new(0);
    let result = runner.run(&vec(any::<u8>(), 0..length), |choices| {
        played.fetch_add(1, Ordering::Relaxed);
        play(&mut Tape::new(choices)).map_err(TestCaseError::fail)
    });
    match result {
        Ok(()) => {}
        // The story tells more than the bytes of the tape.
        Err(TestError::Fail(story, _)) => panic!("{story}"),
        Err(error) => panic!("{error}"),
    }
    println!("{} sequences", played.load(Ordering::Relaxed));
}
