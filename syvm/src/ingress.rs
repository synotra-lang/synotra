//! A finite external source with wall-paced arrival times relative to simulation time on entry.
use crate::runtime::Input;
use anyhow::{ensure, Result};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

pub(crate) struct Paced {
    events: VecDeque<Input>,
    epoch: Instant,
    base: u64,
}

impl Paced {
    pub fn new(events: Vec<Input>, base: u64) -> Result<Self> {
        let mut previous = base;
        for e in &events {
            ensure!(e.at >= previous, "simulation input time went backwards");
            previous = e.at;
        }
        Ok(Self {
            events: events.into(),
            epoch: Instant::now(),
            base,
        })
    }

    pub fn now(&self) -> u64 {
        self.base
            .saturating_add(self.epoch.elapsed().as_millis() as u64)
    }

    pub fn pop_due(&mut self) -> Option<Input> {
        if self.events.front().is_some_and(|e| e.at <= self.now()) {
            self.events.pop_front()
        } else {
            None
        }
    }

    pub fn next_wait(&self) -> Option<Duration> {
        self.events
            .front()
            .map(|e| Duration::from_millis(e.at.saturating_sub(self.now())))
    }
}
