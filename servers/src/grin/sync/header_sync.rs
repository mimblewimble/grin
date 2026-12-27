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

use chrono::prelude::{DateTime, Utc};
use chrono::Duration;
use rand::seq::SliceRandom;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::chain::{
	self, pihd_params, types::LegacyHeaderRequest, HeaderSyncMode, SyncState, SyncStatus,
};
use crate::common::types::Error;
use crate::core::core::hash::Hash;
use crate::core::core::SegmentIdentifier;
use crate::core::pow::Difficulty;
use crate::p2p::{
	self, types::PeerAddr, types::ReasonForBan, Capabilities, Peer, PIHD_HEADER_SEGMENT_HEIGHT,
};

struct PIHDPeerFailure {
	peer_addr: PeerAddr,
	last_failure: DateTime<Utc>,
	cooldown_until: DateTime<Utc>,
	failure_count: usize,
}

struct LegacyStall {
	waited: Duration,
	answered_work: Difficulty,
	credited: Vec<chain::Tip>,
	retry_at: DateTime<Utc>,
}

pub struct HeaderSync {
	sync_state: Arc<SyncState>,
	peers: Arc<p2p::Peers>,
	chain: Arc<chain::Chain>,
	prev_header_sync: (DateTime<Utc>, u64, u64),
	legacy_stalls: HashMap<PeerAddr, LegacyStall>,
	pihd_peer_failures: Vec<PIHDPeerFailure>,
	pihd_stalling_ts: Option<DateTime<Utc>>,
	pihd_disabled_until: Option<DateTime<Utc>>,
}

impl HeaderSync {
	pub fn new(
		sync_state: Arc<SyncState>,
		peers: Arc<p2p::Peers>,
		chain: Arc<chain::Chain>,
	) -> HeaderSync {
		HeaderSync {
			sync_state,
			peers,
			chain,
			prev_header_sync: (Utc::now(), 0, 0),
			legacy_stalls: HashMap::new(),
			pihd_peer_failures: vec![],
			pihd_stalling_ts: None,
			pihd_disabled_until: None,
		}
	}

	pub(super) fn ready_for_body_sync(&self, height: u64, target: u64) -> bool {
		target > 0
			&& height >= target
			&& self.sync_state.legacy_header_request().is_none()
			&& self.sync_state.pending_pihd_segments_count() == 0
	}

	pub fn check_run(&mut self) -> Result<bool, chain::Error> {
		let state = self.sync_state.clone();
		let mut pending = state.legacy_header_request();
		if state.take_header_sync_reset() {
			state.update(SyncStatus::NoSync);
		}
		let status = state.status();
		match status {
			SyncStatus::HeaderSync { .. } | SyncStatus::BodySync { .. } => {}
			SyncStatus::TxHashsetDone
			| SyncStatus::NoSync
			| SyncStatus::Initial
			| SyncStatus::AwaitingPeers(_) => {
				*pending = None;
				self.legacy_stalls.clear();
			}
			_ => return Ok(false),
		}
		let sync_head = match status {
			SyncStatus::HeaderSync { sync_head, .. } => sync_head,
			_ => self.chain.header_head()?,
		};

		let peers = self
			.peers
			.try_iter()
			.map_err(|e| chain::Error::SyncError(format!("peer snapshot: {:?}", e)))?;
		let connected: HashSet<_> = peers
			.clone()
			.connected()
			.into_iter()
			.map(|p| p.info.addr)
			.collect();
		let retry = self.cleanup_pending_requests(sync_head, &connected, Utc::now(), &mut pending);

		if !self.header_sync_due(sync_head) && !retry {
			return Ok(false);
		}

		let (pihd_peers, pihd_max_height, pihd_max_diff) = if self.pihd_enabled() {
			self.choose_pihd_peers(sync_head, peers.clone())
		} else {
			(vec![], 0, Difficulty::zero())
		};

		if pihd_peers.is_empty() {
			if self
				.sync_state
				.contains_pihd_header_segment(SegmentIdentifier {
					height: PIHD_HEADER_SEGMENT_HEIGHT,
					idx: p2p::types::next_pihd_header_segment_idx(sync_head.height),
				}) {
				return Ok(false);
			}
			let sync_peer = pending
				.as_ref()
				.and_then(|req| peers.clone().connected().by_addr(PeerAddr(req.peer_addr)))
				.filter(|peer| {
					!self.peers.is_blocked(peer.info.addr)
						&& peer.info.total_difficulty() > sync_head.total_difficulty
				})
				.or_else(|| self.choose_sync_peer(peers, sync_head.total_difficulty));
			if let Some(sync_peer) = sync_peer {
				let (peer_height, peer_diff) = {
					let info = sync_peer.info.live_info.read();
					(info.height, info.total_difficulty)
				};

				// Quick check - nothing to sync if we are caught up with the peer.
				if peer_diff <= sync_head.total_difficulty {
					if self.pihd_active() {
						info!(
							"sync: PIHD header sync completed at height {}, total difficulty {}",
							sync_head.height, sync_head.total_difficulty
						);
						self.sync_state.clear_pihd_header_segments();
					}
					return Ok(false);
				}

				if self.pihd_active() {
					info!(
							"sync: PIHD header sync aborted at height {}; falling back to legacy header sync",
							sync_head.height
						);
				}

				let latest = self.sync_state.set_header_sync(
					sync_head,
					HeaderSyncMode::Legacy,
					peer_height,
					peer_diff,
				);
				if peer_diff > latest.total_difficulty {
					self.request_headers(latest, &sync_peer, &mut pending);
				}
			} else if self.pihd_active() {
				info!(
					"sync: PIHD header sync aborted at height {}; no eligible PIHD peers",
					sync_head.height
				);
				self.sync_state.clear_pihd_header_segments();
			}
		} else {
			if !self.pihd_active() {
				info!(
					"sync: PIHD header sync started at height {} with {} eligible peer(s)",
					sync_head.height,
					pihd_peers.len()
				);
			}
			let sync_head = self.sync_state.set_header_sync(
				sync_head,
				HeaderSyncMode::Pihd,
				pihd_max_height,
				pihd_max_diff,
			);
			self.cleanup_pending_requests(sync_head, &connected, Utc::now(), &mut pending);
			self.pihd_header_sync(sync_head, pihd_peers);
		}
		Ok(true)
	}

	fn cleanup_pending_requests(
		&mut self,
		header_head: chain::Tip,
		connected: &HashSet<PeerAddr>,
		now: DateTime<Utc>,
		pending: &mut Option<LegacyHeaderRequest>,
	) -> bool {
		let mut retry = false;
		if header_head.height > self.prev_header_sync.1 {
			self.pihd_stalling_ts = Some(now);
		}
		if self.pihd_active() {
			self.pihd_stalling_ts.get_or_insert(now);
		} else {
			self.pihd_stalling_ts = None;
		}

		let mut failed_peers = HashSet::new();
		self.sync_state.retain_pihd_header_segments(|req| {
			let completed_height = p2p::pihd_header_segment_end_height(req.identifier)
				.unwrap_or(u64::MAX)
				.min(req.target_height);
			let connected = connected.contains(&PeerAddr(req.peer_addr));
			let complete = header_head.height >= completed_height;
			let timeout = now
				> req.request_time
					+ Duration::seconds(pihd_params::PIHD_HEADER_REQUEST_TIMEOUT_SECS);
			if !complete && !req.responded && (timeout || !connected) {
				failed_peers.insert(PeerAddr(req.peer_addr));
			}
			!complete && (req.responded || (connected && !timeout))
		});
		for peer_addr in self.sync_state.take_rejected_pihd_peers() {
			failed_peers.insert(PeerAddr(peer_addr));
		}
		if !failed_peers.is_empty() {
			retry = true;
			for peer_addr in failed_peers {
				if let Some(peer) = self.peers.get_connected_peer(peer_addr) {
					let timeout = pihd_params::PIHD_HEADER_REQUEST_TIMEOUT_SECS * 1000;
					peer.info.live_info.write().pihd_response = Some((timeout, now));
				}
				let failure_count =
					record_pihd_peer_failure(&mut self.pihd_peer_failures, peer_addr, now);
				if failure_count >= pihd_params::MAX_PEER_FAILURES_BEFORE_BLOCK {
					self.block_pihd_peer(peer_addr);
				}
			}
		}
		if self
			.pihd_stalling_ts
			.is_some_and(|at| now > at + Duration::seconds(pihd_params::STALL_FALLBACK_SECS))
		{
			info!(
				"sync: PIHD stalled at height {}, using legacy for {} seconds",
				header_head.height,
				pihd_params::DISABLE_SECS
			);
			self.sync_state.clear_pihd_header_segments();
			self.pihd_stalling_ts = None;
			self.pihd_disabled_until = Some(now + Duration::seconds(pihd_params::DISABLE_SECS));
			retry = true;
		}

		if let Some(req) = pending.as_ref() {
			let timeout = Duration::seconds(pihd_params::LEGACY_HEADER_REQUEST_TIMEOUT_SECS);
			let age = now - req.requested_at;
			let addr = PeerAddr(req.peer_addr);
			if self.legacy_stalls.len() >= p2p::MAX_PEER_ADDRS as usize {
				self.legacy_stalls
					.retain(|peer, _| connected.contains(peer));
			}
			let stall = self.legacy_stalls.entry(addr).or_insert(LegacyStall {
				waited: Duration::zero(),
				answered_work: Difficulty::zero(),
				credited: Vec::new(),
				retry_at: now,
			});
			let stall_timeout = Duration::seconds(120);
			let deadline = (stall_timeout - stall.waited).clamp(Duration::seconds(10), timeout);
			let target = match self.sync_state.status() {
				SyncStatus::HeaderSync {
					highest_diff,
					sync_mode: HeaderSyncMode::Legacy,
					..
				} => Some(highest_diff),
				_ => None,
			};
			let known_answer = req.complete && !req.new_headers;
			let work = header_head.total_difficulty;
			let target_reached = target.is_some_and(|d| d > Difficulty::zero() && work >= d);
			if target.is_some() && connected.contains(&addr) {
				let replay = known_answer
					&& !target_reached
					&& work <= stall.answered_work
					&& (work <= req.head.total_difficulty || stall.credited.contains(&header_head));
				if replay && age <= Duration::seconds(2) || !req.complete && age < deadline {
					return retry;
				}
				if !req.complete {
					stall.retry_at =
						now + Duration::seconds(pihd_params::PEER_TIMEOUT_COOLDOWN_SECS);
				}
			}
			let start = known_answer.then_some(&req.head);
			let credited_progress = (req.complete || req.new_headers)
				&& credit_legacy_header(&self.chain, &mut stall.credited, header_head, start)
					.unwrap_or(false);
			let threshold = stall.answered_work.max(req.head.total_difficulty);
			let fork_progress = credited_progress && work <= threshold;
			let known_progress = work > threshold || fork_progress;
			if req.complete || req.new_headers {
				stall.answered_work = stall.answered_work.max(work);
			}
			let complete = req.complete && header_head != req.head;
			let progress = req.new_headers || (complete && (known_progress || target_reached));
			if progress {
				stall.waited = Duration::zero();
			}
			let elapsed = match req.last_chunk {
				Some((_, at)) if !req.complete => now - at,
				_ => age,
			};
			*pending = None;
			if complete && progress {
				retry = fork_progress;
			} else {
				retry = true;
				stall.waited += elapsed.clamp(Duration::zero(), deadline);
				if stall.waited > stall_timeout
					&& matches!(self.sync_state.status(), SyncStatus::HeaderSync {
						sync_head, sync_mode: HeaderSyncMode::Legacy, ..
					} if sync_head == header_head)
					&& self.peers.get_connected_peer(addr).is_some_and(|peer| {
						peer.info.total_difficulty() > header_head.total_difficulty
					}) {
					if known_answer {
						let reason = "legacy headers made no progress";
						if let Err(e) = self.peers.block_peer(addr, reason) {
							error!("sync: failed to block legacy peer {}: {:?}", addr, e);
						}
						if let Err(e) = self.peers.disconnect_peer(addr, reason) {
							error!("sync: failed to disconnect legacy peer {}: {:?}", addr, e);
						}
					} else {
						self.legacy_stalls.remove(&addr);
						if let Err(e) = self.peers.ban_peer(addr, ReasonForBan::FraudHeight) {
							error!("sync: failed to ban peer {}: {:?}", addr, e);
						}
					}
				}
			}
		}
		retry
	}

	fn block_pihd_peer(&self, peer_addr: PeerAddr) {
		if self.peers.is_blocked(peer_addr) {
			debug!(
				"sync: peer {} already blocked after PIHD header segment failure",
				peer_addr
			);
			return;
		}

		let _ = self
			.peers
			.block_peer(peer_addr, "PIHD header segment failure");
		let is_outbound = self.peers.iter().outbound().by_addr(peer_addr).is_some();
		if is_outbound {
			debug!(
				"sync: disconnecting outbound peer {} after PIHD header segment failure",
				peer_addr
			);
			if let Err(e) = self
				.peers
				.disconnect_peer(peer_addr, "PIHD header segment failure")
			{
				debug!(
					"sync: failed to disconnect PIHD peer {} after header segment failure: {:?}",
					peer_addr, e
				);
			}
		}
	}

	fn pihd_peer_available(&self, peer_addr: PeerAddr, now: DateTime<Utc>) -> bool {
		!self
			.pihd_peer_failures
			.iter()
			.any(|failure| failure.peer_addr == peer_addr && failure.cooldown_until > now)
	}

	fn pihd_enabled(&self) -> bool {
		self.pihd_disabled_until
			.is_none_or(|until| Utc::now() >= until)
	}

	fn pihd_active(&self) -> bool {
		self.pihd_enabled()
			&& matches!(
				self.sync_state.status(),
				SyncStatus::HeaderSync {
					sync_mode: HeaderSyncMode::Pihd,
					..
				}
			)
	}

	fn header_sync_due(&mut self, header_head: chain::Tip) -> bool {
		let now = Utc::now();
		let (timeout, latest_height, prev_height) = self.prev_header_sync;

		// received all necessary headers, can ask for more
		let all_headers_received =
			header_head.height >= prev_height + (p2p::MAX_BLOCK_HEADERS as u64) - 4;
		// no headers processed, and we're past timeout, need to ask for more
		let stalling = header_head.height <= latest_height && now > timeout;

		// always enable header sync on initial state transition from NoSync / Initial
		let force_sync = matches!(
			self.sync_state.status(),
			SyncStatus::NoSync | SyncStatus::Initial | SyncStatus::AwaitingPeers(_)
		);

		if force_sync || all_headers_received || stalling {
			self.prev_header_sync = (
				now + Duration::seconds(10),
				header_head.height,
				header_head.height,
			);
			true
		} else {
			// resetting the timeout as long as we progress
			if header_head.height > latest_height {
				self.prev_header_sync =
					(now + Duration::seconds(2), header_head.height, prev_height);
			}
			false
		}
	}

	fn choose_sync_peer(
		&self,
		peers: p2p::PeersIter<std::vec::IntoIter<Arc<Peer>>>,
		local_diff: Difficulty,
	) -> Option<Arc<Peer>> {
		let now = Utc::now();
		let mut candidates: Vec<_> = peers
			.with_capabilities(Capabilities::HEADER_HIST)
			.connected()
			.with_filter(|p| !self.peers.is_blocked(p.info.addr))
			.with_difficulty(|diff| diff > local_diff)
			.into_iter()
			.collect();
		candidates.shuffle(&mut rand::thread_rng());
		candidates.into_iter().max_by_key(|peer| {
			let addr = peer.info.addr;
			let stall = self.legacy_stalls.get(&addr);
			let available =
				self.pihd_peer_available(addr, now) && stall.is_none_or(|s| s.retry_at <= now);
			(
				available,
				peer.info.total_difficulty(),
				stall.is_none_or(|s| s.waited == Duration::zero()),
				peer.info.is_outbound(),
			)
		})
	}

	fn choose_pihd_peers(
		&self,
		sync_head: chain::Tip,
		peers: p2p::PeersIter<std::vec::IntoIter<Arc<Peer>>>,
	) -> (Vec<Arc<Peer>>, u64, Difficulty) {
		let now = Utc::now();
		let mut candidates: Vec<_> = peers
			.with_capabilities(Capabilities::HEADER_HIST | Capabilities::PIHD_HIST)
			.connected()
			.with_difficulty(|x| x > sync_head.total_difficulty)
			.with_filter(|p| {
				p.info.height() > sync_head.height
					&& self.pihd_peer_available(p.info.addr, now)
					&& !self.peers.is_blocked(p.info.addr)
			})
			.into_iter()
			.collect();
		let max_height = candidates
			.iter()
			.map(|p| p.info.height())
			.max()
			.unwrap_or(0);
		let max_diff = candidates
			.iter()
			.map(|p| p.info.total_difficulty())
			.max()
			.unwrap_or(Difficulty::zero());
		candidates.shuffle(&mut rand::thread_rng());
		(candidates, max_height, max_diff)
	}

	fn pihd_header_sync(&mut self, sync_head: chain::Tip, mut peers: Vec<Arc<Peer>>) {
		let now = Utc::now();
		self.pihd_peer_failures
			.retain(|failure| retain_pihd_peer_failure(failure, now));
		let initial = (pihd_params::MAX_REQUESTS_PER_TICK / peers.len().max(2)).max(1);
		let expiry = Duration::seconds(pihd_params::PEER_FAILURE_WINDOW_SECS);
		let timeout = pihd_params::PIHD_HEADER_REQUEST_TIMEOUT_SECS * 1000;
		let mut attempts = 0;
		let next_idx = p2p::types::next_pihd_header_segment_idx(sync_head.height);
		let mut segment_idx = next_idx;
		while self.sync_state.pending_pihd_segments_count() < pihd_params::MAX_IN_FLIGHT_SEGMENTS
			&& attempts < pihd_params::MAX_REQUESTS_PER_TICK
		{
			let identifier = SegmentIdentifier {
				height: PIHD_HEADER_SEGMENT_HEIGHT,
				idx: segment_idx,
			};
			let Some(start_height) = p2p::pihd_header_segment_start_height(identifier) else {
				return;
			};
			if self.sync_state.contains_pihd_header_segment(identifier) {
				segment_idx += 1;
				continue;
			}
			let lookahead = segment_idx > next_idx;
			let peer = peers
				.iter()
				.filter(|peer| peer.info.height() >= start_height)
				.filter_map(|peer| {
					let pending = self
						.sync_state
						.pending_pihd_segments_count_from(peer.info.addr.0);
					let response = peer.info.live_info.read().pihd_response;
					let limit = match response {
						None => initial,
						Some((_, at)) if at + expiry <= now => 2,
						Some((ms, _)) => (timeout / ms.max(1)).max(2) as usize,
					};
					let available =
						pending < limit.min(pihd_params::MAX_IN_FLIGHT_SEGMENTS_PER_PEER);
					// Wait for the fastest peer only when fetching ahead
					(available || lookahead && self.pihd_peer_failures.is_empty()).then_some((
						peer,
						available,
						pihd_peer_key(response, pending, peer.info.is_outbound(), lookahead, now),
					))
				})
				.min_by_key(|(_, _, key)| *key);
			let Some((peer, true, _)) = peer else { return };
			debug!(
				"Ask header segment {:?} from {} (response_ms: {:?})",
				identifier,
				peer.info.addr,
				peer.info.live_info.read().pihd_response.map(|(ms, _)| ms)
			);
			let Some(request) = self.sync_state.request_pihd_header_segment(
				identifier,
				peer.info.addr.0,
				peer.info.height(),
			) else {
				return;
			};
			attempts += 1;
			if let Err(e) = peer.send_header_segment_request(identifier) {
				self.sync_state.remove_pihd_header_segment(&request);
				debug!("PIHD header request to {} failed: {:?}", peer.info.addr, e);
				let addr = peer.info.addr;
				peers.retain(|p| p.info.addr != addr);
				continue;
			}
			segment_idx += 1;
		}
	}

	/// Request some block headers from a peer to advance us.
	fn request_headers(
		&mut self,
		sync_head: chain::Tip,
		peer: &Peer,
		pending: &mut Option<LegacyHeaderRequest>,
	) {
		if pending.is_some() {
			return;
		}
		if let Ok(locator) = self.get_locator(sync_head) {
			debug!(
				"sync: request_headers: asking {} for headers, {:?}",
				peer.info.addr, locator,
			);

			*pending = Some(LegacyHeaderRequest {
				peer_addr: peer.info.addr.0,
				head: sync_head,
				locator: locator.clone(),
				requested_at: Utc::now(),
				complete: false,
				last_chunk: None,
				new_headers: false,
			});
			if peer.send_header_request(locator).is_err() {
				*pending = None;
			}
		}
	}

	/// Build a locator based on header_head.
	fn get_locator(&self, sync_head: chain::Tip) -> Result<Vec<Hash>, Error> {
		let heights = get_locator_heights(sync_head.height);
		let locator = self.chain.get_locator_hashes(sync_head, &heights)?;
		Ok(locator)
	}
}

fn credit_legacy_header(
	chain: &chain::Chain,
	credited: &mut Vec<chain::Tip>,
	tip: chain::Tip,
	start: Option<&chain::Tip>,
) -> Result<bool, chain::Error> {
	const MAX_CREDITED_TIPS: usize = 8;

	if credited.contains(&tip) {
		return Ok(false);
	}
	let mut replace = None;
	let start = start.filter(|h| h.height > tip.height && !credited.contains(h));
	for (i, old) in credited.iter().chain(start).enumerate() {
		if old.height == tip.height {
			if old.last_block_h == tip.last_block_h {
				return Ok(false);
			}
			continue;
		}
		let (higher, lower) = if old.height > tip.height {
			(*old, tip)
		} else {
			(tip, *old)
		};
		if chain.get_locator_hashes(higher, &[lower.height])?.first() == Some(&lower.last_block_h) {
			if old.height > tip.height {
				return Ok(false);
			}
			replace = Some(i);
		}
	}
	if let Some(i) = replace {
		credited[i] = tip;
	} else if credited.len() < MAX_CREDITED_TIPS {
		credited.push(tip);
	} else {
		return Ok(false);
	}
	Ok(true)
}

fn pihd_peer_key(
	response: Option<(i64, DateTime<Utc>)>,
	pending: usize,
	outbound: bool,
	lookahead: bool,
	now: DateTime<Utc>,
) -> (bool, i64, bool, usize) {
	let timeout_ms = pihd_params::PIHD_HEADER_REQUEST_TIMEOUT_SECS * 1000;
	// Estimates at or above the timeout do not age out
	let response = response.filter(|(ms, received)| {
		*ms >= timeout_ms
			|| *received + Duration::seconds(pihd_params::PEER_FAILURE_WINDOW_SECS) > now
	});
	let queued_ms = (pending as i64).saturating_mul(p2p::msg::MIN_MSG_INTERVAL_MS as i64);
	let score = match response {
		Some((ms, _)) => ms
			.max(p2p::msg::MIN_MSG_INTERVAL_MS as i64)
			.saturating_add(queued_ms),
		None if lookahead && pending == 0 => 0,
		None => timeout_ms
			.saturating_mul(pending as i64 + 1)
			.saturating_sub(1),
	};
	(
		response.is_some_and(|(ms, _)| ms >= timeout_ms),
		score,
		!outbound,
		pending,
	)
}

fn retain_pihd_peer_failure(failure: &PIHDPeerFailure, now: DateTime<Utc>) -> bool {
	failure.last_failure + Duration::seconds(pihd_params::PEER_FAILURE_WINDOW_SECS) > now
		|| failure.cooldown_until > now
}

fn record_pihd_peer_failure(
	failures: &mut Vec<PIHDPeerFailure>,
	peer_addr: PeerAddr,
	now: DateTime<Utc>,
) -> usize {
	failures.retain(|failure| retain_pihd_peer_failure(failure, now));
	let cooldown_until = now + Duration::seconds(pihd_params::PEER_TIMEOUT_COOLDOWN_SECS);
	if let Some(failure) = failures
		.iter_mut()
		.find(|failure| failure.peer_addr == peer_addr)
	{
		failure.last_failure = now;
		failure.cooldown_until = cooldown_until;
		failure.failure_count = failure.failure_count.saturating_add(1);
		failure.failure_count
	} else {
		failures.push(PIHDPeerFailure {
			peer_addr,
			last_failure: now,
			cooldown_until,
			failure_count: 1,
		});
		1
	}
}

// current height back to 0 decreasing in powers of 2
fn get_locator_heights(height: u64) -> Vec<u64> {
	let mut current = height;
	let mut heights = vec![];
	while current > 0 {
		heights.push(current);
		if heights.len() >= (p2p::MAX_LOCATORS as usize) - 1 {
			break;
		}
		let next = 2u64.pow(heights.len() as u32);
		current = current.saturating_sub(next)
	}
	heights.push(0);
	heights
}

#[cfg(test)]
mod test {
	use super::*;
	use crate::core::{genesis, global, pow};

	fn stall(head: chain::Tip, now: DateTime<Utc>, seconds: i64) -> LegacyStall {
		LegacyStall {
			waited: Duration::seconds(seconds),
			answered_work: head.total_difficulty,
			credited: vec![head],
			retry_at: now,
		}
	}

	fn with_header_sync<T>(f: impl FnOnce(&mut HeaderSync) -> T) -> T {
		global::init_global_chain_type(global::ChainTypes::AutomatedTesting);
		global::set_local_chain_type(global::ChainTypes::AutomatedTesting);
		let tmp = tempfile::tempdir().unwrap();
		let dir = tmp.path().to_str().unwrap().to_owned();
		{
			let chain = Arc::new(
				chain::Chain::init(
					dir.clone(),
					Arc::new(chain::types::NoopAdapter {}),
					genesis::genesis_dev(),
					pow::verify_size,
					false,
					None,
				)
				.unwrap(),
			);
			let peers = Arc::new(p2p::Peers::new(
				p2p::store::PeerStore::new(&dir).unwrap(),
				Arc::new(p2p::DummyAdapter {}),
				p2p::P2PConfig::default(),
			));
			let mut sync = HeaderSync::new(Arc::new(SyncState::new()), peers, chain);
			f(&mut sync)
		}
	}

	#[test]
	fn test_header_responses() {
		use super::super::state_sync::pibd_candidates;
		use crate::chain::{pibd_params, store::DifficultyIter, Options};
		use crate::common::adapters::{NetToChainAdapter, PoolToChainAdapter, PoolToNetAdapter};
		use crate::core::consensus;
		use crate::core::core::pmmr::segment::{Segment, SegmentType, SegmentTypeIdentifier};
		use crate::core::core::{hash::Hashed, BlockHeader};
		use crate::p2p::{
			types::{Direction, PeerInfo, PeerLiveInfo},
			ChainAdapter,
		};
		use crate::util::RwLock;
		use std::slice;
		let (adapter, state, sender) = with_header_sync(|sync| {
			let chain = sync.chain.clone();
			let state = sync.sync_state.clone();
			let genesis = chain.genesis();
			let genesis_tip = (&genesis).into();
			let mut header = genesis.clone();
			let proof_size = global::proofsize();
			let edge_bits = global::min_edge_bits();
			let mine = |header: &mut BlockHeader, difficulty| {
				pow::pow_size(header, difficulty, proof_size, edge_bits).unwrap();
			};
			let mut headers = vec![];
			for size in [1, 3] {
				let prev = header.clone();
				header.height += 1;
				header.prev_hash = prev.hash();
				header.timestamp += Duration::seconds(60);
				header.output_mmr_size = size;
				header.kernel_mmr_size = size;
				let next = consensus::next_difficulty(
					header.height,
					DifficultyIter::from(prev.hash(), chain.store()),
				);
				header.pow.total_difficulty = prev.total_difficulty() + next.difficulty;
				header.pow.secondary_scaling = next.secondary_scaling;
				chain.set_prev_root_only(&mut header).unwrap();
				mine(&mut header, next.difficulty);
				chain
					.sync_block_headers(slice::from_ref(&header), (&prev).into(), Options::SYNC)
					.unwrap();
				headers.push(header.clone());
			}
			let head = chain.header_head().unwrap();
			let work = head.total_difficulty;
			let pool = Arc::new(RwLock::new(crate::pool::TransactionPool::new(
				Default::default(),
				Arc::new(PoolToChainAdapter::new()),
				Arc::new(PoolToNetAdapter::new(Default::default())),
			)));
			let adapter = NetToChainAdapter::new(
				state.clone(),
				chain.clone(),
				pool,
				Default::default(),
				vec![],
			);
			let sender = PeerInfo {
				capabilities: Capabilities::HEADER_HIST | Capabilities::PIHD_HIST,
				user_agent: "test".into(),
				version: crate::core::ser::ProtocolVersion::local(),
				addr: PeerAddr("127.0.0.1:13414".parse().unwrap()),
				direction: Direction::Outbound,
				live_info: Arc::new(RwLock::new(PeerLiveInfo::new(work))),
			};
			let now = Utc::now();
			let request = |head, complete| LegacyHeaderRequest {
				peer_addr: sender.addr.0,
				head,
				locator: chain
					.get_locator_hashes(head, &get_locator_heights(head.height))
					.unwrap(),
				requested_at: now,
				last_chunk: None,
				complete,
				new_headers: false,
			};
			let status = |head, goal| SyncStatus::HeaderSync {
				sync_head: head,
				sync_mode: HeaderSyncMode::Legacy,
				highest_height: 2,
				highest_diff: goal,
			};
			let start_request = |tip| {
				state.update(status(tip, work));
				*state.legacy_header_request() = Some(request(tip, false));
			};
			start_request(head);
			assert!(!sync.ready_for_body_sync(head.height, head.height));
			let foreign = PeerInfo {
				addr: PeerAddr("127.0.0.1:13415".parse().unwrap()),
				..sender.clone()
			};
			assert!(adapter.headers_received(&headers[..1], &foreign).unwrap());
			assert_eq!(state.status(), status(head, work));

			// Completing a known replay charges its own wait, not another peer's.
			let addr = sender.addr;
			let other = foreign.addr;
			let connected = HashSet::from([addr]);
			sync.legacy_stalls.insert(addr, stall(head, now, 9));
			sync.legacy_stalls.insert(other, stall(head, now, 17));
			state.update(status(head, work + Difficulty::from_num(1)));
			for (seconds, waited) in [(3, 12), (4, 16)] {
				let mut pending = Some(request(genesis_tip, true));
				assert!(!sync.cleanup_pending_requests(head, &connected, now, &mut pending));
				let retry_at = now + Duration::seconds(seconds);
				assert!(sync.cleanup_pending_requests(head, &connected, retry_at, &mut pending));
				assert!(pending.is_none());
				assert_eq!(sync.legacy_stalls[&addr].waited, Duration::seconds(waited));
			}
			state.update(status(head, work));

			// Fresh fork data must forgive only its peer, even before the last chunk.
			let mut fork = headers[0].clone();
			fork.timestamp += Duration::seconds(1);
			let difficulty = fork.total_difficulty() - genesis.total_difficulty();
			mine(&mut fork, difficulty);
			let fork_tip = (&fork).into();
			let fork_headers = slice::from_ref(&fork);
			let receive_chunk = |headers: &[BlockHeader], remaining| {
				adapter
					.headers_received_chunk(headers, remaining, &sender)
					.unwrap()
			};
			sync.legacy_stalls.insert(addr, stall(head, now, 120));
			assert!(receive_chunk(fork_headers, 1));
			let mut pending = state.legacy_header_request();
			let chunk = pending.as_mut().unwrap();
			assert!(!chunk.complete);
			let received = chunk.last_chunk.unwrap().1;
			chunk.requested_at = received - Duration::seconds(9);
			let retry_at = received + Duration::seconds(1);
			assert!(sync.cleanup_pending_requests(fork_tip, &connected, retry_at, &mut pending));
			assert_eq!(sync.legacy_stalls[&addr].waited, Duration::seconds(1));
			assert!(!sync.peers.is_banned(addr));
			assert_eq!(sync.legacy_stalls[&other].waited, Duration::seconds(17));
			drop(pending);

			// A chunk from an older response must leave the current request open.
			start_request(genesis_tip);
			assert!(receive_chunk(&headers[1..], 1));
			let last_chunk = state.legacy_header_request().as_ref().unwrap().last_chunk;
			assert!(last_chunk.is_none());
			assert!(adapter.headers_received(&headers, &sender).unwrap());
			assert!(state.legacy_header_request().as_ref().unwrap().complete);

			start_request(genesis_tip);
			assert!(receive_chunk(&headers[..1], 1));
			assert!(!receive_chunk(fork_headers, 0));
			assert!(state.legacy_header_request().is_none());

			// A delayed known duplicate must not hide a useful final answer.
			start_request((&headers[0]).into());
			assert!(adapter.headers_received(&headers[..1], &sender).unwrap());
			assert!(adapter.headers_received(&headers[1..], &sender).unwrap());
			assert_eq!(state.status(), status(head, work));
			let mut pending = state.legacy_header_request();
			assert!(!sync.cleanup_pending_requests(head, &connected, now, &mut pending));
			assert!(pending.is_none());
			drop(pending);

			// A known ancestor is not a fork even without previous credit
			let retry_at = now + Duration::seconds(9);
			let ancestor = (&headers[0]).into();
			let mut replay = Some(request(head, true));
			sync.legacy_stalls.remove(&addr);
			sync.cleanup_pending_requests(ancestor, &connected, retry_at, &mut replay);
			assert_eq!(sync.legacy_stalls[&addr].waited, Duration::seconds(9));

			// A known fork below the request head still clears its own wait
			start_request(head);
			sync.legacy_stalls.insert(addr, stall(head, now, 119));
			assert!(adapter.headers_received(fork_headers, &sender).unwrap());
			let mut pending = state.legacy_header_request();
			sync.cleanup_pending_requests(fork_tip, &connected, retry_at, &mut pending);
			assert!(pending.is_none());
			assert_eq!(sync.legacy_stalls[&addr].waited, Duration::zero());
			assert!(!sync.peers.is_blocked(addr));
			let credited = &mut sync.legacy_stalls.get_mut(&addr).unwrap().credited;
			assert!(!credit_legacy_header(&chain, credited, fork_tip, None).unwrap());
			assert!(!credit_legacy_header(&chain, credited, head, None).unwrap());
			drop(pending);

			let mut bad = fork;
			bad.prev_root = Hash::default();
			mine(&mut bad, difficulty);
			let batch = [bad, headers[1].clone()];
			for headers in [&batch[..1], &batch[..]] {
				assert_eq!(
					chain.sync_block_headers(headers, head, Options::SYNC),
					Err(chain::Error::InvalidRoot)
				);
				assert!(chain.get_block_header(&batch[0].hash()).is_err());
			}

			// Expected PIHD length belongs to the request, not the later live height.
			state.update(SyncStatus::NoSync);
			state.set_header_sync(genesis_tip, HeaderSyncMode::Pihd, 2, work);
			let id = SegmentIdentifier { height: 9, idx: 0 };
			let receive = |height, segment: &[BlockHeader]| {
				state
					.request_pihd_header_segment(id, sender.addr.0, 2)
					.unwrap();
				sender.update(height, work);
				adapter
					.receive_header_segment(id, segment, &sender)
					.unwrap();
				let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
				while state.pending_pihd_segments_count() != 0 {
					assert!(std::time::Instant::now() < deadline);
					std::thread::sleep(std::time::Duration::from_millis(5));
				}
			};
			receive(1, &headers[..1]);
			assert_eq!(state.take_rejected_pihd_peers(), vec![sender.addr.0]);

			let mut orphan = headers.clone();
			orphan[0].prev_hash = Hash::default();
			receive(512, &orphan);
			assert_eq!(state.take_rejected_pihd_peers(), vec![sender.addr.0]);

			receive(512, &headers);
			assert!(
				matches!(state.status(), SyncStatus::HeaderSync { sync_head, .. } if sync_head == head)
			);

			// Use more bitmap segments than fit in the request window
			header.output_mmr_size = crate::core::core::pmmr::insertion_to_pmmr_index(1 << 23);
			let de = chain.desegmenter(&header).unwrap();
			let mut de = de.write();
			let d = de.as_mut().unwrap();
			let bitmap = pibd_candidates(d, &state, 0).pop().unwrap();
			state.add_pibd_segment(&bitmap, sender.addr.0, header.hash());
			let candidates = pibd_candidates(d, &state, 1);
			assert_eq!(candidates.len(), pibd_params::SEGMENT_REQUEST_COUNT);
			assert!(!candidates.contains(&bitmap));
			state.remove_pibd_segment(&bitmap);
			(adapter, state, sender)
		});

		// The worker must release the request even when the chain is gone
		let segment: Segment<_> =
			crate::core::ser::deserialize_default(&mut std::io::repeat(0)).unwrap();
		let id = SegmentTypeIdentifier::new(SegmentType::Kernel, segment.identifier());
		state.add_pibd_segment(&id, sender.addr.0, Hash::default());
		assert!(adapter
			.receive_kernel_segment(Hash::default(), segment, &sender)
			.unwrap());
		adapter.stop_worker();
		assert!(!state.contains_pibd_segment(&id));
	}

	#[test]
	fn test_legacy_peer_selection() {
		use crate::p2p::handshake::Handshake;
		use std::net::{TcpListener, TcpStream};
		with_header_sync(|sync| {
			let connections = [10, 9].map(|work| {
				let listener = TcpListener::bind("127.0.0.1:0").unwrap();
				let addr = PeerAddr(listener.local_addr().unwrap());
				let remote = std::thread::spawn(move || {
					global::set_local_chain_type(global::ChainTypes::AutomatedTesting);
					Peer::accept(
						listener.accept().unwrap().0,
						Capabilities::HEADER_HIST | Capabilities::PIHD_HIST,
						Difficulty::from_num(work),
						&Handshake::new(Hash::default(), Default::default()),
						Arc::new(p2p::DummyAdapter {}),
					)
					.unwrap()
				});
				let peer = Peer::connect(
					TcpStream::connect(addr.0).unwrap(),
					Capabilities::HEADER_HIST,
					Difficulty::from_num(1),
					PeerAddr("127.0.0.1:13414".parse().unwrap()),
					&Handshake::new(Hash::default(), Default::default()),
					Arc::new(p2p::DummyAdapter {}),
				)
				.unwrap();
				let peer = Arc::new(peer);
				sync.peers.add_connected(peer.clone()).unwrap();
				(peer, remote.join().unwrap())
			});
			let (first, second) = (&connections[0].0, &connections[1].0);
			let (failed, healthy) = (first.info.addr, second.info.addr);
			let choose = |sync: &HeaderSync, diff| {
				sync.choose_sync_peer(sync.peers.try_iter().unwrap(), Difficulty::from_num(diff))
					.map(|peer| peer.info.addr)
			};
			let now = Utc::now();
			record_pihd_peer_failure(&mut sync.pihd_peer_failures, failed, now);
			assert_eq!(choose(sync, 0), Some(healthy));
			assert_eq!(choose(sync, 9), Some(failed));
			record_pihd_peer_failure(&mut sync.pihd_peer_failures, healthy, now);
			assert_eq!(choose(sync, 0), Some(failed));

			let state = sync.sync_state.clone();
			let head = sync.chain.header_head().unwrap();
			let work = head.total_difficulty;
			let goal = work + Difficulty::from_num(2);
			let request = |peer_addr, seconds, complete| LegacyHeaderRequest {
				peer_addr,
				head,
				locator: vec![head.last_block_h],
				requested_at: Utc::now() - Duration::seconds(seconds),
				last_chunk: None,
				complete,
				new_headers: false,
			};
			first.info.update(head.height, goal);
			second.info.update(8192, work + Difficulty::from_num(1));
			sync.pihd_peer_failures.clear();
			state.set_header_sync(head, HeaderSyncMode::Legacy, head.height + 512, goal);
			sync.legacy_stalls.insert(failed, stall(head, now, 9));
			assert_eq!(choose(sync, 0), Some(failed));
			second.info.update(8192, goal);
			for _ in 0..20 {
				assert_eq!(choose(sync, 0), Some(healthy));
			}
			second.info.update(8192, work + Difficulty::from_num(1));
			*state.legacy_header_request() = Some(request(failed.0, 6, false));
			sync.prev_header_sync = (Utc::now() - Duration::seconds(1), head.height, head.height);

			// The actual PIHD transition must retain unfinished legacy wait.
			assert!(sync.check_run().unwrap());
			assert!(sync.pihd_active());
			assert!(state.legacy_header_request().is_none());
			assert!(sync.legacy_stalls[&failed].waited >= Duration::seconds(15));
			assert_eq!(state.pending_pihd_segments_count(), 4);
			for (ms, expected) in [(3_500, 5), (300, 8)] {
				second.info.live_info.write().pihd_response = Some((ms, now));
				sync.pihd_header_sync(head, vec![second.clone()]);
				assert_eq!(state.pending_pihd_segments_count(), expected);
			}

			state.retain_pihd_header_segments(|req| req.identifier.idx != 0);
			second.info.live_info.write().pihd_response = Some((2_800, now));
			first.info.update(8192, goal);
			for (ms, expected) in [(5_000, 8), (300, 12)] {
				first.info.live_info.write().pihd_response = Some((ms, now));
				sync.pihd_header_sync(head, vec![first.clone(), second.clone()]);
				assert_eq!(state.pending_pihd_segments_count(), expected);
			}
			state.clear_pihd_header_segments();

			sync.pihd_disabled_until = Some(Utc::now() + Duration::seconds(120));
			state.set_header_sync(head, HeaderSyncMode::Legacy, 8192, goal);
			for (age, expected) in [(12, failed), (30, healthy)] {
				*state.legacy_header_request() = Some(request(failed.0, age, false));
				sync.check_run().unwrap();
				let next = state.legacy_header_request().as_ref().unwrap().peer_addr;
				assert_eq!(next, expected.0);
			}
			assert!(sync.pihd_peer_failures.is_empty());

			// Withdrawing a higher-work claim preserves the budget without a ban.
			sync.legacy_stalls.insert(failed, stall(head, now, 110));
			for (diff, banned) in [(goal, false), (work, false), (goal, true)] {
				first.info.update(head.height, diff);
				state.set_header_sync(head, HeaderSyncMode::Legacy, head.height + 512, goal);
				*state.legacy_header_request() = Some(request(failed.0, 11, false));
				assert!(sync.check_run().unwrap());
				assert_eq!(sync.peers.is_banned(failed), banned);
				if !banned {
					let stall = &sync.legacy_stalls[&failed];
					let expected = if diff == work { 130 } else { 120 };
					assert!(stall.waited >= Duration::seconds(expected));
					assert_eq!(stall.answered_work, work);
					assert_eq!(stall.credited, [head]);
				}
			}
			sync.legacy_stalls.insert(healthy, stall(head, now, 119));
			*state.legacy_header_request() = Some(request(healthy.0, 11, true));
			sync.check_run().unwrap();
			assert!(sync.peers.is_blocked(healthy) && !sync.peers.is_banned(healthy));
			for (peer, remote) in connections {
				peer.stop("test complete");
				remote.stop("test complete");
			}
		});
	}

	#[test]
	fn test_pihd_peer_order() {
		let now = Utc::now();
		let key =
			|ms, pending, outbound| pihd_peer_key(Some((ms, now)), pending, outbound, true, now);
		assert!(key(15, 2, false) < key(1_000, 0, true));
		assert!(key(200, 0, true) < key(15, 2, true));
		assert!(key(100, 0, true) < key(100, 0, false));
		let next = |ms, outbound| pihd_peer_key(Some((ms, now)), 0, outbound, false, now);
		assert!(next(100, false) < next(15_000, true));
		assert!(pihd_peer_key(None, 0, true, true, now) < key(15, 0, true));
		assert!(key(15, 1, true) < pihd_peer_key(None, 0, true, false, now));
		assert!(pihd_peer_key(None, 2, true, true, now) < pihd_peer_key(None, 3, true, true, now));
		let timeout = pihd_params::PIHD_HEADER_REQUEST_TIMEOUT_SECS * 1000;
		let later = now + Duration::seconds(pihd_params::PEER_FAILURE_WINDOW_SECS + 1);
		assert!(pihd_peer_key(Some((1_000, now)), 0, true, true, later) < key(200, 0, true));
		assert!(key(1_000, 0, false) < pihd_peer_key(Some((timeout, now)), 0, true, true, later));
	}

	#[test]
	fn test_pihd_retry() {
		with_header_sync(|sync| {
			let state = sync.sync_state.clone();
			let head = sync.chain.header_head().unwrap();
			state.set_header_sync(head, HeaderSyncMode::Pihd, 4096, Difficulty::zero());
			sync.prev_header_sync = (Utc::now() + Duration::seconds(10), head.height, head.height);
			let id = SegmentIdentifier { height: 9, idx: 0 };
			let peer = "127.0.0.1:13414".parse().unwrap();
			state.request_pihd_header_segment(id, peer, 4096).unwrap();
			assert!(!sync.header_sync_due(head));
			assert!(!sync.ready_for_body_sync(1, 1));
			assert!(sync.check_run().unwrap());
			assert!(sync.ready_for_body_sync(1, 1));
			let connected = HashSet::from([PeerAddr(peer)]);
			let request = state.request_pihd_header_segment(id, peer, 4096).unwrap();
			let deadline = request.request_time
				+ Duration::seconds(pihd_params::PIHD_HEADER_REQUEST_TIMEOUT_SECS);
			let expired = deadline + Duration::seconds(1);
			assert!(!sync.cleanup_pending_requests(head, &connected, deadline, &mut None));
			assert!(sync.cleanup_pending_requests(head, &connected, expired, &mut None));
			assert_eq!(state.pending_pihd_segments_count(), 0);
			let fresh = state.request_pihd_header_segment(id, peer, 4096).unwrap();
			assert!(!state.mark_pihd_header_segment_responded(&request));
			state.mark_pihd_header_segment_responded(&fresh);
			assert!(!sync.cleanup_pending_requests(head, &HashSet::new(), expired, &mut None));
			assert_eq!(state.pending_pihd_segments_count(), 1);
			sync.pihd_peer_failures.clear();
			let stalled = sync.pihd_stalling_ts.unwrap()
				+ Duration::seconds(pihd_params::STALL_FALLBACK_SECS);
			assert!(!sync.cleanup_pending_requests(head, &connected, stalled, &mut None));
			let fallback = stalled + Duration::seconds(1);
			assert!(sync.cleanup_pending_requests(head, &connected, fallback, &mut None));
			assert_eq!(state.pending_pihd_segments_count(), 0);
			assert!(sync.pihd_peer_failures.is_empty());
			let disabled_until = Some(fallback + Duration::seconds(pihd_params::DISABLE_SECS));
			assert_eq!(sync.pihd_disabled_until, disabled_until);
			let stall = LegacyStall {
				waited: Duration::seconds(9),
				answered_work: Difficulty::zero(),
				credited: vec![],
				retry_at: expired,
			};
			sync.legacy_stalls.insert(PeerAddr(peer), stall);
			state.reset();
			state.set_header_sync(head, HeaderSyncMode::Legacy, 4096, Difficulty::zero());
			sync.check_run().unwrap();
			assert!(sync.legacy_stalls.is_empty());
		});
	}

	#[test]
	fn test_get_locator_heights() {
		assert_eq!(get_locator_heights(0), vec![0]);
		assert_eq!(get_locator_heights(1), vec![1, 0]);
		assert_eq!(get_locator_heights(2), vec![2, 0]);
		assert_eq!(get_locator_heights(3), vec![3, 1, 0]);
		assert_eq!(get_locator_heights(10), vec![10, 8, 4, 0]);
		assert_eq!(get_locator_heights(100), vec![100, 98, 94, 86, 70, 38, 0]);
		assert_eq!(
			get_locator_heights(1000),
			vec![1000, 998, 994, 986, 970, 938, 874, 746, 490, 0]
		);
		// check the locator is still a manageable length, even for large numbers of
		// headers
		assert_eq!(
			get_locator_heights(10000),
			vec![10000, 9998, 9994, 9986, 9970, 9938, 9874, 9746, 9490, 8978, 7954, 5906, 1810, 0,]
		);
	}

	#[test]
	fn test_pihd_segment_start_height() {
		assert_eq!(
			p2p::pihd_header_segment_capacity(),
			p2p::MAX_BLOCK_HEADERS as u64
		);
		assert_eq!(
			p2p::pihd_header_segment_start_height(SegmentIdentifier {
				height: PIHD_HEADER_SEGMENT_HEIGHT,
				idx: 0
			}),
			Some(1)
		);
		assert_eq!(
			p2p::pihd_header_segment_start_height(SegmentIdentifier {
				height: PIHD_HEADER_SEGMENT_HEIGHT,
				idx: 1
			}),
			Some(p2p::pihd_header_segment_capacity() + 1)
		);
		assert_eq!(
			p2p::pihd_header_segment_start_height(SegmentIdentifier {
				height: PIHD_HEADER_SEGMENT_HEIGHT,
				idx: u64::MAX
			}),
			None
		);
	}

	#[test]
	fn test_pihd_peer_failure_count() {
		let peer_addr = PeerAddr("127.0.0.1:13414".parse().unwrap());
		let now = Utc::now();
		let mut failures = vec![];

		assert_eq!(record_pihd_peer_failure(&mut failures, peer_addr, now), 1);
		assert_eq!(
			record_pihd_peer_failure(&mut failures, peer_addr, now + Duration::seconds(10)),
			2
		);
		assert_eq!(
			record_pihd_peer_failure(&mut failures, peer_addr, now + Duration::seconds(20)),
			3
		);
		assert_eq!(failures.len(), 1);
		assert_eq!(
			failures[0].cooldown_until,
			now + Duration::seconds(20 + pihd_params::PEER_TIMEOUT_COOLDOWN_SECS)
		);
	}

	#[test]
	fn test_pihd_peer_failure_expiry() {
		let peer_addr = PeerAddr("127.0.0.1:13414".parse().unwrap());
		let now = Utc::now();
		let old = now - Duration::seconds(pihd_params::PEER_FAILURE_WINDOW_SECS + 1);
		let mut failures = vec![PIHDPeerFailure {
			peer_addr,
			last_failure: old,
			cooldown_until: old + Duration::seconds(pihd_params::PEER_TIMEOUT_COOLDOWN_SECS),
			failure_count: 2,
		}];

		assert_eq!(record_pihd_peer_failure(&mut failures, peer_addr, now), 1);
		assert_eq!(failures.len(), 1);
		assert_eq!(failures[0].last_failure, now);
	}
}
