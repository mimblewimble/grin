// Copyright 2021 The Grin Developers
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::collections::VecDeque;
use std::convert::TryInto;
/// Utility to track the rate of data transfers
use std::time::SystemTime;

struct Entry {
	bytes: u64,
	timestamp: u64,
	quiet: bool,
}

/// A rate counter tracks the number of transfers, the amount of data
/// exchanged and the rate of transfer (via a few timers) over the last
/// minute. The counter does not try to be accurate and update times
/// proactively, instead it only does so lazily. As a result, produced
/// rates are worst-case estimates.
pub struct RateCounter {
	last_min_entries: VecDeque<Entry>,
}

impl Default for RateCounter {
	fn default() -> Self {
		Self::new()
	}
}

impl RateCounter {
	/// Instantiate a new rate counter
	pub fn new() -> RateCounter {
		RateCounter {
			last_min_entries: VecDeque::new(),
		}
	}

	/// Increments number of bytes transferred, updating counts and rates.
	pub fn inc(&mut self, bytes: u64) {
		self.record(bytes, false);
	}

	/// Count bytes without counting a message or delaying the next send
	pub fn inc_quiet(&mut self, bytes: u64) {
		self.record(bytes, true);
	}

	fn record(&mut self, bytes: u64, quiet: bool) {
		let timestamp = millis_since_epoch();
		self.last_min_entries.push_back(Entry {
			bytes,
			timestamp,
			quiet,
		});
		while self
			.last_min_entries
			.front()
			.is_some_and(|entry| entry.timestamp + 60_000 < timestamp)
		{
			self.last_min_entries.pop_front();
		}
	}

	/// Number of bytes counted in the last minute.
	/// Includes "quiet" byte increments.
	pub fn bytes_per_min(&self) -> u64 {
		let cutoff = millis_since_epoch().saturating_sub(60_000);
		self.last_min_entries
			.iter()
			.skip_while(|entry| entry.timestamp < cutoff)
			.map(|entry| entry.bytes)
			.sum()
	}

	/// Count of increases in the last minute.
	/// Excludes "quiet" byte increments.
	pub fn count_per_min(&self) -> u64 {
		self.last_min_entries.iter().filter(|x| !x.quiet).count() as u64
	}

	/// Elapsed time in ms since the last entry.
	/// We use this to rate limit when sending.
	pub fn elapsed_since_last_msg(&self) -> Option<u64> {
		self.last_min_entries
			.back()
			.filter(|entry| !entry.quiet)
			.map(|x| millis_since_epoch().saturating_sub(x.timestamp))
	}
}

// turns out getting the millisecs since epoch in Rust isn't as easy as it
// could be
fn millis_since_epoch() -> u64 {
	SystemTime::now()
		.duration_since(SystemTime::UNIX_EPOCH)
		.map(|since_epoch| since_epoch.as_millis().try_into().unwrap_or(0))
		.unwrap_or(0)
}

#[test]
fn quiet_bytes_expire_independently() {
	let mut counter = RateCounter::new();
	counter.inc(100);
	counter.inc_quiet(20);
	assert_eq!(counter.count_per_min(), 1);
	counter.last_min_entries[0].timestamp -= 60_001;
	assert_eq!(counter.bytes_per_min(), 20);
	counter.inc_quiet(30);
	assert_eq!(counter.bytes_per_min(), 50);
	assert_eq!(counter.count_per_min(), 0);
	assert_eq!(counter.elapsed_since_last_msg(), None);
}
