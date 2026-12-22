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

use crate::util::RwLock;
use std::collections::HashMap;
use std::fs::File;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use rand::prelude::*;

use crate::chain;
use crate::chain::txhashset::BitmapChunk;
use crate::core::core;
use crate::core::core::hash::{Hash, Hashed};
use crate::core::core::{OutputIdentifier, Segment, SegmentIdentifier, TxKernel};
use crate::core::global;
use crate::core::pow::Difficulty;
use crate::peer::Peer;
use crate::store::{PeerData, PeerStore, State};
use crate::types::{
	is_private_ip, Capabilities, ChainAdapter, Error, HeaderSegmentAcceptance, NetAdapter,
	P2PConfig, PeerAddr, PeerInfo, ReasonForBan, TxHashSetRead, MAX_PEER_ADDRS,
};
use crate::util::secp::pedersen::RangeProof;
use chrono::prelude::*;
use chrono::Duration;

const LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

pub struct Peers {
	pub adapter: Arc<dyn ChainAdapter>,
	store: PeerStore,
	peers: RwLock<HashMap<PeerAddr, Arc<Peer>>>,
	blocked: RwLock<HashMap<PeerAddr, (DateTime<Utc>, u32)>>,
	config: P2PConfig,
}

impl Peers {
	pub fn new(store: PeerStore, adapter: Arc<dyn ChainAdapter>, config: P2PConfig) -> Peers {
		Peers {
			adapter,
			store,
			config,
			peers: RwLock::new(HashMap::new()),
			blocked: RwLock::new(HashMap::new()),
		}
	}

	/// Adds the peer to our internal peer mapping and records the connection.
	pub fn add_connected(&self, peer: Arc<Peer>) -> Result<(), Error> {
		let peer_data = Self::connected_peer_data(&peer.info);
		let previous = {
			// Scope for peers vector lock - don't hold the peers lock while adding to db.
			let mut peers = self.peers.try_write_for(LOCK_TIMEOUT).ok_or_else(|| {
				error!("add_connected: failed to get peers lock");
				Error::Timeout
			})?;
			debug!("Adding newly connected peer {}.", peer_data.addr);
			peers.insert(peer_data.addr, peer.clone())
		};
		if let Some(previous) = previous {
			if !Arc::ptr_eq(&previous, &peer) {
				previous.stop("connection replaced");
			}
		}
		self.save_connected_peer(&peer_data);
		Ok(())
	}

	/// Records a successful connection without adding the peer to the connected map.
	pub(crate) fn record_connected(&self, peer_info: &PeerInfo) {
		self.save_connected_peer(&Self::connected_peer_data(peer_info));
	}

	fn connected_peer_data(peer_info: &PeerInfo) -> PeerData {
		PeerData {
			addr: peer_info.addr,
			capabilities: peer_info.capabilities,
			user_agent: peer_info.user_agent.clone(),
			flags: State::Healthy,
			last_banned: 0,
			ban_reason: ReasonForBan::None,
			last_connected: Utc::now().timestamp(),
			last_attempt: Utc::now().timestamp(),
		}
	}

	fn save_connected_peer(&self, peer_data: &PeerData) {
		// Do not save private peer.
		if !is_private_ip(&peer_data.addr.0.ip()) {
			debug!("Saving newly connected peer {}.", peer_data.addr);
			if let Err(e) = self.save_peer(peer_data) {
				error!("Could not save connected peer address: {:?}", e);
			}
		} else {
			debug!("Do not save connected private peer {}.", peer_data.addr);
		}
	}

	/// Add a peer as banned to block future connections, usually due to failed
	/// handshake
	pub fn add_banned(&self, addr: PeerAddr, ban_reason: ReasonForBan) -> Result<(), Error> {
		// Avoid banning every local/LAN node behind the same private IP.
		if is_private_ip(&addr.0.ip()) {
			debug!(
				"Not persisting pre-handshake ban for private peer {}.",
				addr
			);
			return Ok(());
		}
		let peer_data = PeerData {
			addr,
			capabilities: Capabilities::UNKNOWN,
			user_agent: "".to_string(),
			flags: State::Banned,
			last_banned: Utc::now().timestamp(),
			ban_reason,
			last_connected: Utc::now().timestamp(),
			last_attempt: Utc::now().timestamp(),
		};
		debug!("Banning peer {}.", addr);
		self.save_peer(&peer_data)
	}

	/// Check if this peer address is already known (are we already connected to it)?
	/// We try to get the read lock but if we experience contention
	/// and this attempt fails then return an error allowing the caller
	/// to decide how best to handle this.
	pub fn is_known(&self, addr: PeerAddr) -> Result<bool, Error> {
		let peers = self.peers.try_read_for(LOCK_TIMEOUT).ok_or_else(|| {
			error!("is_known: failed to get peers lock");
			Error::Internal
		})?;
		Ok(peers.contains_key(&addr))
	}

	/// Iterator over our current peers.
	/// This allows us to hide try_read_for() behind a cleaner interface.
	/// PeersIter lets us chain various adaptors for convenience.
	pub fn iter(&self) -> PeersIter<impl Iterator<Item = Arc<Peer>>> {
		let peers = match self.peers.try_read_for(LOCK_TIMEOUT) {
			Some(peers) => peers.values().cloned().collect(),
			None => {
				error!("connected_peers: failed to get peers lock");
				vec![]
			}
		};
		PeersIter {
			iter: peers.into_iter(),
		}
	}

	/// Get a peer we're connected to by address.
	pub fn get_connected_peer(&self, addr: PeerAddr) -> Option<Arc<Peer>> {
		self.iter().connected().by_addr(addr)
	}

	/// Checks whether the connection closed or was replaced
	pub fn is_peer_disconnected(&self, peer: &Arc<Peer>) -> bool {
		!peer.is_connected()
			|| self.peers.try_read().is_some_and(|peers| {
				!peers
					.get(&peer.info.addr)
					.is_some_and(|connected| Arc::ptr_eq(connected, peer))
			})
	}

	pub fn is_banned(&self, peer_addr: PeerAddr) -> bool {
		if let Ok((peer, _)) = self.store.get_peer(peer_addr) {
			return peer.flags == State::Banned;
		}
		false
	}

	/// Ban a peer, disconnecting it if we're currently connected
	pub fn ban_peer(&self, peer_addr: PeerAddr, ban_reason: ReasonForBan) -> Result<(), Error> {
		// Update the peer in peers db or save new if not found.
		if !is_private_ip(&peer_addr.0.ip()) && self.exists_peer(peer_addr)? {
			self.update_state(peer_addr, State::Banned)?;
		} else {
			self.save_peer(&PeerData {
				addr: peer_addr,
				capabilities: Capabilities::UNKNOWN,
				user_agent: "".to_string(),
				flags: State::Banned,
				last_banned: Utc::now().timestamp(),
				ban_reason,
				last_connected: Utc::now().timestamp(),
				last_attempt: Utc::now().timestamp(),
			})?;
		}

		// Update the peer in the peers Vec
		match self.get_connected_peer(peer_addr) {
			Some(peer) => {
				debug!("Banning peer {}", peer_addr);
				// setting peer status will get it removed at the next clean_peer
				peer.send_ban_reason(ban_reason)?;
				peer.set_banned();
				peer.stop("banning peer");
				let mut peers = self.peers.try_write_for(LOCK_TIMEOUT).ok_or_else(|| {
					error!("ban_peer: failed to get peers lock");
					Error::PeerException
				})?;
				peers.remove(&peer.info.addr);
				Ok(())
			}
			None => Err(Error::PeerNotFound),
		}
	}

	/// Unban a peer, checks if it exists and banned then unban
	pub fn unban_peer(&self, peer_addr: PeerAddr) -> Result<(), Error> {
		debug!("unban_peer: peer {}", peer_addr);
		if self.is_banned(peer_addr) {
			self.store.unban_peer(peer_addr).map_err(Error::Store)
		} else {
			Err(Error::PeerNotBanned)
		}
	}

	fn broadcast<F>(&self, obj_name: &str, inner: F) -> u32
	where
		F: Fn(&Peer) -> Result<bool, Error>,
	{
		let mut count = 0;

		for p in self.iter().connected() {
			match inner(&p) {
				Ok(true) => count += 1,
				Ok(false) => (),
				Err(e) => {
					debug!(
						"Error sending {:?} to peer {:?}: {:?}",
						obj_name, p.info.addr, e
					);

					let mut peers = match self.peers.try_write_for(LOCK_TIMEOUT) {
						Some(peers) => peers,
						None => {
							error!("broadcast: failed to get peers lock");
							break;
						}
					};
					p.stop("broadcast error");
					if peers
						.get(&p.info.addr)
						.is_some_and(|peer| Arc::ptr_eq(peer, &p))
					{
						peers.remove(&p.info.addr);
					}
				}
			}
		}
		count
	}

	/// Broadcast a compact block to all our connected peers.
	/// This is only used when initially broadcasting a newly mined block.
	pub fn broadcast_compact_block(&self, b: &core::CompactBlock) {
		let count = self.broadcast("compact block", |p| p.send_compact_block(b));
		debug!(
			"broadcast_compact_block: {}, {} at {}, to {} peers, done.",
			b.hash(),
			b.header.pow.total_difficulty,
			b.header.height,
			count,
		);
	}

	/// Broadcast a block header to all our connected peers.
	/// A peer implementation may drop the broadcast request
	/// if it knows the remote peer already has the header.
	pub fn broadcast_header(&self, bh: &core::BlockHeader) {
		let count = self.broadcast("header", |p| p.send_header(bh));
		debug!(
			"broadcast_header: {}, {} at {}, to {} peers, done.",
			bh.hash(),
			bh.pow.total_difficulty,
			bh.height,
			count,
		);
	}

	/// Broadcasts the provided transaction to all our connected peers.
	/// A peer implementation may drop the broadcast request
	/// if it knows the remote peer already has the transaction.
	pub fn broadcast_transaction(&self, tx: &core::Transaction) {
		let count = self.broadcast("transaction", |p| p.send_transaction(tx));
		debug!(
			"broadcast_transaction: {} to {} peers, done.",
			tx.hash(),
			count,
		);
	}

	/// Ping all our connected peers. Always automatically expects a pong back
	/// or disconnects. This acts as a liveness test.
	pub fn check_all(&self, total_difficulty: Difficulty, height: u64) {
		for p in self.iter().connected() {
			if let Err(e) = p.send_ping(total_difficulty, height) {
				debug!("Error pinging peer {:?}: {:?}", p.info.addr, e);
				let mut peers = match self.peers.try_write_for(LOCK_TIMEOUT) {
					Some(peers) => peers,
					None => {
						error!("check_all: failed to get peers lock");
						break;
					}
				};
				if peers
					.get(&p.info.addr)
					.is_none_or(|peer| !Arc::ptr_eq(peer, &p))
				{
					continue;
				}
				// Mark peer as defunct after ping failure.
				let _ = self.update_state(p.info.addr, State::Defunct);
				p.stop("ping error");
				peers.remove(&p.info.addr);
			}
		}
	}

	/// Convenience for reading all peer data from the db.
	pub fn all_peer_data(&self) -> Vec<PeerData> {
		match self.store.iter_batch() {
			Ok(batch) => match batch.peers_iter() {
				Ok(iter) => iter
					.filter(|p| p.is_ok())
					.map(|p| p.ok().unwrap())
					.collect(),
				Err(e) => {
					error!("failed to get all peer data: {:?}", e);
					vec![]
				}
			},
			Err(e) => {
				error!("failed to get all peer data: {:?}", e);
				vec![]
			}
		}
	}

	/// Find peers in store (not necessarily connected) and return their data
	pub fn find_peers(&self, state: State, cap: Capabilities, count: usize) -> Vec<PeerData> {
		match self.store.iter_batch() {
			Ok(batch) => batch.find_peers(state, cap, count).unwrap_or_else(|e| {
				error!("failed to find peers: {:?}", e);
				vec![]
			}),
			Err(e) => {
				error!("failed to find peers: {:?}", e);
				vec![]
			}
		}
	}

	/// Get peer in store by address
	pub fn get_peer(&self, peer_addr: PeerAddr) -> Result<PeerData, Error> {
		let (p, _) = self.store.get_peer(peer_addr).map_err(Error::from)?;
		Ok(p)
	}

	/// Whether we've already seen a peer with the provided address
	pub fn exists_peer(&self, peer_addr: PeerAddr) -> Result<bool, Error> {
		let (e, _) = self.store.exists_peer(peer_addr).map_err(Error::from)?;
		Ok(e)
	}

	/// Saves updated information about a peer
	pub fn save_peer(&self, p: &PeerData) -> Result<(), Error> {
		self.store.save_peer(p).map_err(From::from)
	}

	/// Saves updated information about mulitple peers in batch
	pub fn save_peers(&self, p: Vec<PeerData>) -> Result<(), Error> {
		let public_peers = p
			.iter()
			.filter(|p| !is_private_ip(&p.addr.0.ip()))
			.collect::<Vec<&PeerData>>();
		self.store.save_peers(public_peers).map_err(From::from)
	}

	/// Updates the state of a peer in store
	pub fn update_state(&self, peer_addr: PeerAddr, new_state: State) -> Result<(), Error> {
		self.store
			.update_state(peer_addr, new_state)
			.map_err(From::from)
	}

	/// Iterate over the peer list and prune all peers we have
	/// lost connection to or have been deemed problematic.
	/// Also avoid connected peer count getting too high.
	pub fn clean_peers(
		&self,
		max_inbound_count: usize,
		max_outbound_count: usize,
		config: P2PConfig,
	) {
		let preferred_peers = config.peers_preferred.unwrap_or_default();

		let mut rm = vec![];

		// build a list of peers to be cleaned up
		{
			for peer in self.iter() {
				if peer.is_banned() {
					debug!("clean_peers {:?}, peer banned", peer.info.addr);
					rm.push((peer, "peer banned"));
				} else if !peer.is_connected() {
					debug!("clean_peers {:?}, not connected", peer.info.addr);
					rm.push((peer, "peer disconnected"));
				} else if peer.is_abusive() {
					let received = peer.tracker().received_bytes.read().count_per_min();
					let sent = peer.tracker().sent_bytes.read().count_per_min();
					debug!(
						"clean_peers {:?}, abusive ({} sent, {} recv)",
						peer.info.addr, sent, received,
					);
					let _ = self.ban_peer(peer.info.addr, ReasonForBan::None);
					rm.push((peer, "abusive peer"));
				} else {
					let (stuck, diff) = peer.is_stuck();
					match self.adapter.total_difficulty() {
						Ok(total_difficulty) => {
							if stuck && diff < total_difficulty {
								debug!("clean_peers {:?}, stuck peer", peer.info.addr);
								let _ = self.update_state(peer.info.addr, State::Defunct);
								rm.push((peer, "stuck peer"));
							}
						}
						Err(e) => error!("failed to get total difficulty: {:?}", e),
					}
				}
			}
		}

		// closure to build an iterator of our inbound peers
		let outbound_peers = || self.iter().outbound().connected().into_iter();

		// check here to make sure we don't have too many outgoing connections
		// Preferred peers are treated preferentially here.
		// Also choose outbound peers with lowest total difficulty to drop.
		let excess_outgoing_count = outbound_peers().count().saturating_sub(max_outbound_count);
		if excess_outgoing_count > 0 {
			let mut peers: Vec<_> = outbound_peers()
				.filter(|peer| !preferred_peers.matches_addr(&peer.info.addr))
				.collect();
			peers.sort_unstable_by_key(|peer| peer.info.total_difficulty());
			rm.extend(
				peers
					.into_iter()
					.take(excess_outgoing_count)
					.map(|peer| (peer, "excess outbound peer")),
			);
		}

		// closure to build an iterator of our inbound peers
		let inbound_peers = || self.iter().inbound().connected().into_iter();

		// check here to make sure we don't have too many incoming connections
		let excess_incoming_count = inbound_peers().count().saturating_sub(max_inbound_count);
		if excess_incoming_count > 0 {
			rm.extend(
				inbound_peers()
					.filter(|peer| !preferred_peers.matches_addr(&peer.info.addr))
					.take(excess_incoming_count)
					.map(|peer| (peer, "excess inbound peer")),
			);
		}

		// now clean up peer map based on the list to remove
		{
			let mut peers = match self.peers.try_write_for(LOCK_TIMEOUT) {
				Some(peers) => peers,
				None => {
					error!("clean_peers: failed to get peers lock");
					return;
				}
			};
			for (peer, reason) in rm {
				let addr = peer.info.addr;
				if peers
					.get(&addr)
					.is_some_and(|current| Arc::ptr_eq(current, &peer))
				{
					peer.stop(reason);
					peers.remove(&addr);
				}
			}
		}
	}

	pub fn stop(&self) {
		let mut peers = self.peers.write();
		for peer in peers.values() {
			peer.stop("stop all peers");
		}
		for (_, peer) in peers.drain() {
			peer.wait();
		}
	}

	/// Disconnect a peer without banning it.
	pub fn disconnect_peer(&self, peer_addr: PeerAddr, reason: &str) -> Result<(), Error> {
		let mut peers = self.peers.try_write_for(LOCK_TIMEOUT).ok_or_else(|| {
			error!("disconnect_peer: failed to get peers lock");
			Error::PeerException
		})?;
		match peers.remove(&peer_addr) {
			Some(peer) => {
				warn!("disconnecting peer {} ({})", peer_addr, reason);
				peer.stop(reason);
				Ok(())
			}
			None => Ok(()),
		}
	}

	/// Whether this peer has been blocked.
	pub fn is_blocked(&self, peer_addr: PeerAddr) -> bool {
		match self.blocked.try_read_for(LOCK_TIMEOUT) {
			Some(peers) => match peers.get(&peer_addr) {
				None => false,
				Some((expiry, _)) => expiry > &Utc::now(),
			},
			None => {
				error!("is_blocked: failed to get blocked lock");
				false
			}
		}
	}

	/// Temporarily block a peer without banning it.
	pub fn block_peer(&self, peer_addr: PeerAddr, reason: &str) -> Result<(), Error> {
		let mut blocked = self.blocked.try_write_for(LOCK_TIMEOUT).ok_or_else(|| {
			error!("block_peer: failed to get blocked lock");
			Error::PeerException
		})?;

		let times = match blocked.get(&peer_addr) {
			Some((_, times)) => times + 1,
			None => 1,
		};
		let duration = match times {
			1 => 60,
			2 => 180,
			_ => 600,
		};
		let expiry = Utc::now() + Duration::seconds(duration);
		blocked.insert(peer_addr, (expiry, times));

		warn!(
			"p2p: block peer {} ({}) for {} seconds after {} timeout(s)",
			peer_addr, reason, duration, times
		);
		Ok(())
	}

	/// Clear all temporarily blocked peers.
	pub fn unblock_peers(&self) -> Result<(), Error> {
		let mut blocked = self.blocked.try_write_for(LOCK_TIMEOUT).ok_or_else(|| {
			error!("unblock_peers: failed to get blocked lock");
			Error::PeerException
		})?;
		blocked.clear();
		Ok(())
	}

	/// We have enough outbound connected peers
	pub fn enough_outbound_peers(&self) -> bool {
		let required_outbound = self
			.config
			.peers_allow
			.as_ref()
			.filter(|peers| !peers.peers.is_empty())
			.map(|peers| peers.peers.len())
			.unwrap_or_else(|| self.config.peer_min_preferred_outbound_count() as usize)
			.min(self.config.peer_max_outbound_count() as usize);
		self.iter().outbound().connected().count() >= required_outbound
	}

	/// Removes those peers that seem to have expired
	pub fn remove_expired(&self) {
		let now = Utc::now();

		// Delete defunct peers from storage
		if let Ok(batch) = self.store.iter_batch() {
			let _ = batch.delete_peers(|peer| {
				let diff = now - Utc.timestamp_opt(peer.last_connected, 0).unwrap();

				let should_remove = peer.flags == State::Defunct
					&& diff > Duration::seconds(global::PEER_EXPIRATION_REMOVE_TIME);

				if should_remove {
					debug!(
						"removing peer {:?}: last connected {} days {} hours {} minutes ago.",
						peer.addr,
						diff.num_days(),
						diff.num_hours(),
						diff.num_minutes()
					);
				}

				should_remove
			});
		}
	}
}

impl ChainAdapter for Peers {
	fn total_difficulty(&self) -> Result<Difficulty, chain::Error> {
		self.adapter.total_difficulty()
	}

	fn total_height(&self) -> Result<u64, chain::Error> {
		self.adapter.total_height()
	}

	fn get_transaction(&self, kernel_hash: Hash) -> Option<core::Transaction> {
		self.adapter.get_transaction(kernel_hash)
	}

	fn tx_kernel_received(
		&self,
		kernel_hash: Hash,
		peer_info: &PeerInfo,
	) -> Result<bool, chain::Error> {
		self.adapter.tx_kernel_received(kernel_hash, peer_info)
	}

	fn transaction_received(
		&self,
		tx: core::Transaction,
		stem: bool,
	) -> Result<bool, chain::Error> {
		self.adapter.transaction_received(tx, stem)
	}

	fn block_received(
		&self,
		b: core::Block,
		peer_info: &PeerInfo,
		opts: chain::Options,
	) -> Result<bool, chain::Error> {
		let hash = b.hash();
		if !self.adapter.block_received(b, peer_info, opts)? {
			// if the peer sent us a block that's intrinsically bad
			// they are either mistaken or malevolent, both of which require a ban
			debug!(
				"Received a bad block {} from  {}, the peer will be banned",
				hash, peer_info.addr,
			);
			self.ban_peer(peer_info.addr, ReasonForBan::BadBlock)
				.map_err(|e| chain::Error::Other(format!("ban peer error: {:?}", e)))?;
			Ok(false)
		} else {
			Ok(true)
		}
	}

	fn compact_block_received(
		&self,
		cb: core::CompactBlock,
		peer_info: &PeerInfo,
	) -> Result<bool, chain::Error> {
		let hash = cb.hash();
		if !self.adapter.compact_block_received(cb, peer_info)? {
			// if the peer sent us a block that's intrinsically bad
			// they are either mistaken or malevolent, both of which require a ban
			debug!(
				"Received a bad compact block {} from  {}, the peer will be banned",
				hash, peer_info.addr
			);
			self.ban_peer(peer_info.addr, ReasonForBan::BadCompactBlock)
				.map_err(|e| chain::Error::Other(format!("ban peer error: {:?}", e)))?;
			Ok(false)
		} else {
			Ok(true)
		}
	}

	fn header_received(
		&self,
		bh: core::BlockHeader,
		peer_info: &PeerInfo,
	) -> Result<bool, chain::Error> {
		if !self.adapter.header_received(bh, peer_info)? {
			// if the peer sent us a block header that's intrinsically bad
			// they are either mistaken or malevolent, both of which require a ban
			self.ban_peer(peer_info.addr, ReasonForBan::BadBlockHeader)
				.map_err(|e| chain::Error::Other(format!("ban peer error: {:?}", e)))?;
			Ok(false)
		} else {
			Ok(true)
		}
	}

	fn headers_received(
		&self,
		headers: &[core::BlockHeader],
		peer_info: &PeerInfo,
	) -> Result<bool, chain::Error> {
		if !self.adapter.headers_received(headers, peer_info)? {
			// if the peer sent us a block header that's intrinsically bad
			// they are either mistaken or malevolent, both of which require a ban
			self.ban_peer(peer_info.addr, ReasonForBan::BadBlockHeader)
				.map_err(|e| chain::Error::Other(format!("ban peer error: {:?}", e)))?;
			Ok(false)
		} else {
			Ok(true)
		}
	}

	fn locate_headers(&self, hs: &[Hash]) -> Result<Vec<core::BlockHeader>, chain::Error> {
		self.adapter.locate_headers(hs)
	}

	fn locate_header_segment(
		&self,
		id: SegmentIdentifier,
		peer_info: &PeerInfo,
	) -> Result<Option<Vec<core::BlockHeader>>, chain::Error> {
		self.adapter.locate_header_segment(id, peer_info)
	}

	fn get_block(&self, h: Hash, peer_info: &PeerInfo) -> Option<core::Block> {
		self.adapter.get_block(h, peer_info)
	}

	fn txhashset_read(&self, h: Hash) -> Option<TxHashSetRead> {
		self.adapter.txhashset_read(h)
	}

	fn txhashset_archive_header(&self) -> Result<core::BlockHeader, chain::Error> {
		self.adapter.txhashset_archive_header()
	}

	fn txhashset_receive_ready(&self) -> bool {
		self.adapter.txhashset_receive_ready()
	}

	fn txhashset_write(
		&self,
		h: Hash,
		txhashset_data: File,
		peer_info: &PeerInfo,
	) -> Result<bool, chain::Error> {
		if self.adapter.txhashset_write(h, txhashset_data, peer_info)? {
			debug!(
				"Received a bad txhashset data from {}, the peer will be banned",
				peer_info.addr
			);
			self.ban_peer(peer_info.addr, ReasonForBan::BadTxHashSet)
				.map_err(|e| chain::Error::Other(format!("ban peer error: {:?}", e)))?;
			Ok(true)
		} else {
			Ok(false)
		}
	}

	fn txhashset_download_update(
		&self,
		start_time: DateTime<Utc>,
		downloaded_size: u64,
		total_size: u64,
	) -> bool {
		self.adapter
			.txhashset_download_update(start_time, downloaded_size, total_size)
	}

	fn get_tmp_dir(&self) -> PathBuf {
		self.adapter.get_tmp_dir()
	}

	fn get_tmpfile_pathname(&self, tmpfile_name: String) -> PathBuf {
		self.adapter.get_tmpfile_pathname(tmpfile_name)
	}

	fn get_kernel_segment(
		&self,
		hash: Hash,
		id: SegmentIdentifier,
	) -> Result<Segment<TxKernel>, chain::Error> {
		self.adapter.get_kernel_segment(hash, id)
	}

	fn get_bitmap_segment(
		&self,
		hash: Hash,
		id: SegmentIdentifier,
	) -> Result<(Segment<BitmapChunk>, Hash), chain::Error> {
		self.adapter.get_bitmap_segment(hash, id)
	}

	fn get_output_segment(
		&self,
		hash: Hash,
		id: SegmentIdentifier,
	) -> Result<(Segment<OutputIdentifier>, Hash), chain::Error> {
		self.adapter.get_output_segment(hash, id)
	}

	fn get_rangeproof_segment(
		&self,
		hash: Hash,
		id: SegmentIdentifier,
	) -> Result<Segment<RangeProof>, chain::Error> {
		self.adapter.get_rangeproof_segment(hash, id)
	}

	fn receive_bitmap_segment(
		&self,
		block_hash: Hash,
		output_root: Hash,
		segment: Segment<BitmapChunk>,
		peer_info: &PeerInfo,
	) -> Result<bool, chain::Error> {
		if !self
			.adapter
			.receive_bitmap_segment(block_hash, output_root, segment, peer_info)?
		{
			self.block_peer(peer_info.addr, "unexpected bitmap PIBD segment")
				.map_err(|e| chain::Error::Other(format!("block peer error: {:?}", e)))?;
			Ok(false)
		} else {
			Ok(true)
		}
	}

	fn receive_output_segment(
		&self,
		block_hash: Hash,
		bitmap_root: Hash,
		segment: Segment<OutputIdentifier>,
		peer_info: &PeerInfo,
	) -> Result<bool, chain::Error> {
		if !self
			.adapter
			.receive_output_segment(block_hash, bitmap_root, segment, peer_info)?
		{
			self.block_peer(peer_info.addr, "unexpected output PIBD segment")
				.map_err(|e| chain::Error::Other(format!("block peer error: {:?}", e)))?;
			Ok(false)
		} else {
			Ok(true)
		}
	}

	fn receive_rangeproof_segment(
		&self,
		block_hash: Hash,
		segment: Segment<RangeProof>,
		peer_info: &PeerInfo,
	) -> Result<bool, chain::Error> {
		if !self
			.adapter
			.receive_rangeproof_segment(block_hash, segment, peer_info)?
		{
			self.block_peer(peer_info.addr, "unexpected rangeproof PIBD segment")
				.map_err(|e| chain::Error::Other(format!("block peer error: {:?}", e)))?;
			Ok(false)
		} else {
			Ok(true)
		}
	}

	fn receive_kernel_segment(
		&self,
		block_hash: Hash,
		segment: Segment<TxKernel>,
		peer_info: &PeerInfo,
	) -> Result<bool, chain::Error> {
		if !self
			.adapter
			.receive_kernel_segment(block_hash, segment, peer_info)?
		{
			self.block_peer(peer_info.addr, "unexpected kernel PIBD segment")
				.map_err(|e| chain::Error::Other(format!("block peer error: {:?}", e)))?;
			Ok(false)
		} else {
			Ok(true)
		}
	}

	fn receive_header_segment(
		&self,
		id: SegmentIdentifier,
		headers: &[core::BlockHeader],
		peer_info: &PeerInfo,
	) -> Result<HeaderSegmentAcceptance, chain::Error> {
		match self
			.adapter
			.receive_header_segment(id, headers, peer_info)?
		{
			HeaderSegmentAcceptance::Accepted => Ok(HeaderSegmentAcceptance::Accepted),
			HeaderSegmentAcceptance::Ban => {
				self.ban_peer(peer_info.addr, ReasonForBan::BadBlockHeader)
					.map_err(|e| chain::Error::Other(format!("ban peer error: {:?}", e)))?;
				Ok(HeaderSegmentAcceptance::Ban)
			}
		}
	}
}

impl NetAdapter for Peers {
	/// Find good peers we know with the provided capability and return their
	/// addresses.
	fn find_peer_addrs(&self, capab: Capabilities) -> Vec<PeerAddr> {
		let peers = self.find_peers(State::Healthy, capab, MAX_PEER_ADDRS as usize);
		trace!("find_peer_addrs: {} healthy peers picked", peers.len());
		map_vec!(peers, |p| p.addr)
	}

	/// A list of peers has been received from one of our peers.
	fn peer_addrs_received(&self, peer_addrs: Vec<PeerAddr>) {
		trace!("Received {} peer addrs, saving.", peer_addrs.len());
		let mut to_save: Vec<PeerData> = Vec::new();
		for pa in peer_addrs {
			if let Ok(mut p) = self.get_peer(pa) {
				if p.flags != State::Defunct {
					continue;
				}
				p.flags = State::Unknown;
				to_save.push(p);
			} else {
				let peer = PeerData {
					addr: pa,
					capabilities: Capabilities::UNKNOWN,
					user_agent: "".to_string(),
					flags: State::Unknown,
					last_banned: 0,
					ban_reason: ReasonForBan::None,
					last_connected: 0,
					last_attempt: 0,
				};
				to_save.push(peer);
			}
		}
		if let Err(e) = self.save_peers(to_save) {
			error!("Could not save received peer addresses: {:?}", e);
		}
	}

	fn peer_difficulty(&self, addr: PeerAddr, diff: Difficulty, height: u64) {
		if let Some(peer) = self.get_connected_peer(addr) {
			peer.info.update(height, diff);
		}
	}

	fn is_banned(&self, addr: PeerAddr) -> bool {
		Peers::is_banned(self, addr)
	}
}

pub struct PeersIter<I> {
	iter: I,
}

impl<I: Iterator> IntoIterator for PeersIter<I> {
	type Item = I::Item;
	type IntoIter = I;

	fn into_iter(self) -> Self::IntoIter {
		self.iter
	}
}

impl<I: Iterator<Item = Arc<Peer>>> PeersIter<I> {
	/// Filter peers that are currently connected.
	/// Note: This adaptor takes a read lock internally.
	/// So if we are chaining adaptors then defer this toward the end of the chain.
	pub fn connected(self) -> PeersIter<impl Iterator<Item = Arc<Peer>>> {
		PeersIter {
			iter: self.iter.filter(|p| p.is_connected()),
		}
	}

	/// Filter inbound peers.
	pub fn inbound(self) -> PeersIter<impl Iterator<Item = Arc<Peer>>> {
		PeersIter {
			iter: self.iter.filter(|p| p.info.is_inbound()),
		}
	}

	/// Filter outbound peers.
	pub fn outbound(self) -> PeersIter<impl Iterator<Item = Arc<Peer>>> {
		PeersIter {
			iter: self.iter.filter(|p| p.info.is_outbound()),
		}
	}

	/// Filter to exclude peer by address.
	pub fn exclude(self, addr: Option<SocketAddr>) -> PeersIter<impl Iterator<Item = Arc<Peer>>> {
		PeersIter {
			iter: self.iter.filter(move |p| Some(p.info.addr.0) != addr),
		}
	}

	/// Filter peers with the provided difficulty comparison fn.
	///
	/// with_difficulty(|x| x > diff)
	///
	/// Note: This adaptor takes a read lock internally for each peer.
	/// So if we are chaining adaptors then put this toward later in the chain.
	pub fn with_difficulty<F>(self, f: F) -> PeersIter<impl Iterator<Item = Arc<Peer>>>
	where
		F: Fn(Difficulty) -> bool,
	{
		PeersIter {
			iter: self.iter.filter(move |p| f(p.info.total_difficulty())),
		}
	}

	/// Filter peers that support the provided capabilities.
	pub fn with_capabilities(
		self,
		cap: Capabilities,
	) -> PeersIter<impl Iterator<Item = Arc<Peer>>> {
		PeersIter {
			iter: self.iter.filter(move |p| p.info.capabilities.contains(cap)),
		}
	}

	/// Custom filter.
	pub fn with_filter(
		self,
		f: impl Fn(&Arc<Peer>) -> bool,
	) -> PeersIter<impl Iterator<Item = Arc<Peer>>> {
		PeersIter {
			iter: self.iter.filter(move |p| f(p)),
		}
	}

	pub fn by_addr(&mut self, addr: PeerAddr) -> Option<Arc<Peer>> {
		self.iter.find(|p| p.info.addr == addr)
	}

	/// Choose a random peer from the current (filtered) peers.
	pub fn choose_random(self) -> Option<Arc<Peer>> {
		let mut rng = rand::thread_rng();
		self.iter.choose(&mut rng)
	}

	/// Find the max difficulty of the current (filtered) peers.
	pub fn max_difficulty(self) -> Option<Difficulty> {
		self.iter.map(|p| p.info.total_difficulty()).max()
	}

	/// Count the current (filtered) peers.
	pub fn count(self) -> usize {
		self.iter.count()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{handshake::Handshake, DummyAdapter};
	use std::net::{TcpListener, TcpStream};
	use std::thread;
	use std::time::{Duration as StdDuration, Instant};

	#[test]
	fn replaced_peer() {
		global::set_local_chain_type(global::ChainTypes::AutomatedTesting);
		let dir = tempfile::tempdir().unwrap();
		let peers = Peers::new(
			PeerStore::new(dir.path().to_str().unwrap()).unwrap(),
			Arc::new(DummyAdapter::default()),
			P2PConfig::default(),
		);
		let addr = PeerAddr("127.0.0.1:13414".parse().unwrap());
		let mut clients = Vec::new();
		let mut connect = || {
			let listener = TcpListener::bind("127.0.0.1:0").unwrap();
			let mut socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
			let client = thread::spawn(move || {
				global::set_local_chain_type(global::ChainTypes::AutomatedTesting);
				Handshake::new(Default::default(), Default::default())
					.initiate(Capabilities::UNKNOWN, Difficulty::zero(), addr, &mut socket)
					.unwrap();
				socket
			});
			let (socket, _) = listener.accept().unwrap();
			let peer = Arc::new(
				Peer::accept(
					socket,
					Capabilities::UNKNOWN,
					Difficulty::zero(),
					&Handshake::new(Default::default(), Default::default()),
					Arc::new(DummyAdapter::default()),
				)
				.unwrap(),
			);
			clients.push(client.join().unwrap());
			peer
		};
		let old = connect();
		peers.add_connected(old.clone()).unwrap();
		let current = connect();
		peers.add_connected(current.clone()).unwrap();
		let deadline = Instant::now() + StdDuration::from_secs(5);
		while old.is_connected() && Instant::now() < deadline {
			thread::sleep(StdDuration::from_millis(10));
		}
		assert!(!old.is_connected());
		let next = connect();
		peers.broadcast("replacement", |_| {
			peers.add_connected(next.clone()).unwrap();
			Err(Error::Timeout)
		});
		assert!(Arc::ptr_eq(&peers.get_connected_peer(addr).unwrap(), &next));
		assert!(next.is_connected());
		peers.stop();
	}
}
