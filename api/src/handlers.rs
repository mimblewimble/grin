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

pub mod blocks_api;
pub mod chain_api;
pub mod peers_api;
pub mod pool_api;
pub mod server_api;
pub mod transactions_api;
pub mod utils;
pub mod version_api;

use crate::auth::{
	BasicAuthMiddleware, BasicAuthURIMiddleware, GRIN_BASIC_REALM, GRIN_FOREIGN_BASIC_REALM,
};
use crate::chain::{Chain, SyncState};
use crate::foreign::Foreign;
use crate::foreign_rpc::ForeignRpc;
use crate::owner::{MiningStatsProvider, Owner};
use crate::owner_rpc::OwnerRpc;
use crate::pool;
use crate::pool::{BlockChain, PoolAdapter};
use crate::rest::{ApiServer, Error, TLSConfig};
use crate::router::ResponseFuture;
use crate::router::Router;
use crate::util::to_base64;
use crate::util::RwLock;
use crate::util::StopState;
use crate::web::*;
use crate::{p2p, ApiBody};
use easy_jsonrpc_mw::{Handler, MaybeReply, Params};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use serde::Serialize;
use std::net::SocketAddr;
use std::sync::{Arc, Weak};
use std::thread;
use tokio::sync::{mpsc, Semaphore};

// Limit concurrent blocking RPC requests across owner and foreign APIs
static RPC_REQUESTS: Semaphore = Semaphore::const_new(256);

/// Listener version, providing same API but listening for requests on a
/// port and wrapping the calls
// Keep the existing API startup signature
#[allow(clippy::too_many_arguments)]
pub fn node_apis<B, P>(
	addr: &str,
	chain: Arc<Chain>,
	tx_pool: Arc<RwLock<pool::TransactionPool<B, P>>>,
	peers: Arc<p2p::Peers>,
	sync_state: Arc<SyncState>,
	api_secret: Option<String>,
	foreign_api_secret: Option<String>,
	tls_config: Option<TLSConfig>,
	api_chan: (mpsc::Sender<()>, mpsc::Receiver<()>),
	stop_state: Arc<StopState>,
) -> Result<(), Error>
where
	B: BlockChain + 'static,
	P: PoolAdapter + 'static,
{
	node_apis_with_mining_stats(
		addr,
		chain,
		tx_pool,
		peers,
		sync_state,
		api_secret,
		foreign_api_secret,
		tls_config,
		api_chan,
		stop_state,
		None,
	)
}

/// Start the node APIs with mining stats
#[allow(clippy::too_many_arguments)]
pub fn node_apis_with_mining_stats<B, P>(
	addr: &str,
	chain: Arc<Chain>,
	tx_pool: Arc<RwLock<pool::TransactionPool<B, P>>>,
	peers: Arc<p2p::Peers>,
	sync_state: Arc<SyncState>,
	api_secret: Option<String>,
	foreign_api_secret: Option<String>,
	tls_config: Option<TLSConfig>,
	api_chan: (mpsc::Sender<()>, mpsc::Receiver<()>),
	stop_state: Arc<StopState>,
	mining_stats: Option<MiningStatsProvider>,
) -> Result<(), Error>
where
	B: BlockChain + 'static,
	P: PoolAdapter + 'static,
{
	let mut router = Router::new();

	// Add basic auth to v2 owner API
	if let Some(api_secret) = api_secret {
		let api_basic_auth =
			"Basic ".to_string() + &to_base64(&("grin:".to_string() + &api_secret));
		let basic_auth_middleware = Arc::new(BasicAuthMiddleware::new(
			api_basic_auth,
			&GRIN_BASIC_REALM,
			Some("/v2/foreign".into()),
		));
		router.add_middleware(basic_auth_middleware);
	}

	let api_handler = OwnerAPIHandlerV2::new(
		Arc::downgrade(&chain),
		Arc::downgrade(&peers),
		Arc::downgrade(&sync_state),
		mining_stats,
	);
	router.add_route("/v2/owner", Arc::new(api_handler))?;

	// Add basic auth to v2 foreign API
	if let Some(api_secret) = foreign_api_secret {
		let api_basic_auth =
			"Basic ".to_string() + &to_base64(&("grin:".to_string() + &api_secret));
		let basic_auth_middleware = Arc::new(BasicAuthURIMiddleware::new(
			api_basic_auth,
			&GRIN_FOREIGN_BASIC_REALM,
			"/v2/foreign".into(),
		));
		router.add_middleware(basic_auth_middleware);
	}

	let api_handler = ForeignAPIHandlerV2::new(
		Arc::downgrade(&chain),
		Arc::downgrade(&tx_pool),
		Arc::downgrade(&sync_state),
	);
	router.add_route("/v2/foreign", Arc::new(api_handler))?;

	let mut apis = ApiServer::new();
	warn!("Starting HTTP Node APIs server at {}.", addr);
	let socket_addr: SocketAddr = addr.parse().expect("unable to parse socket address");
	let api_thread = apis.start(socket_addr, router, tls_config, api_chan);

	warn!("HTTP Node listener started.");

	thread::Builder::new()
		.name("api_monitor".to_string())
		.spawn(move || {
			// monitor for stop state is_stopped
			loop {
				thread::sleep(std::time::Duration::from_millis(100));
				if stop_state.is_stopped() {
					let _ = apis.stop();
					break;
				}
			}
		})
		.ok();

	match api_thread {
		Ok(_) => Ok(()),
		Err(e) => {
			error!("HTTP API server failed to start. Err: {}", e);
			Err(e)
		}
	}
}

/// V2 API Handler/Wrapper for owner functions
pub struct OwnerAPIHandlerV2 {
	pub chain: Weak<Chain>,
	pub peers: Weak<p2p::Peers>,
	pub sync_state: Weak<SyncState>,
	pub mining_stats: Option<MiningStatsProvider>,
}

impl OwnerAPIHandlerV2 {
	/// Create a new owner API handler for GET methods
	pub fn new(
		chain: Weak<Chain>,
		peers: Weak<p2p::Peers>,
		sync_state: Weak<SyncState>,
		mining_stats: Option<MiningStatsProvider>,
	) -> Self {
		OwnerAPIHandlerV2 {
			chain,
			peers,
			sync_state,
			mining_stats,
		}
	}
}

impl crate::router::Handler for OwnerAPIHandlerV2 {
	fn post(&self, req: Request<Incoming>) -> ResponseFuture {
		let api = Owner::with_mining_stats(
			self.chain.clone(),
			self.peers.clone(),
			self.sync_state.clone(),
			self.mining_stats.clone(),
		);

		Box::pin(rpc_response(req, move |val| {
			(&api as &dyn OwnerRpc).handle_request(val)
		}))
	}

	fn options(&self, _req: Request<Incoming>) -> ResponseFuture {
		Box::pin(async { Ok(create_ok_response("{}")) })
	}
}

/// V2 API Handler/Wrapper for foreign functions
pub struct ForeignAPIHandlerV2<B, P>
where
	B: BlockChain,
	P: PoolAdapter,
{
	pub chain: Weak<Chain>,
	pub tx_pool: Weak<RwLock<pool::TransactionPool<B, P>>>,
	pub sync_state: Weak<SyncState>,
}

impl<B, P> ForeignAPIHandlerV2<B, P>
where
	B: BlockChain,
	P: PoolAdapter,
{
	/// Create a new foreign API handler for GET methods
	pub fn new(
		chain: Weak<Chain>,
		tx_pool: Weak<RwLock<pool::TransactionPool<B, P>>>,
		sync_state: Weak<SyncState>,
	) -> Self {
		ForeignAPIHandlerV2 {
			chain,
			tx_pool,
			sync_state,
		}
	}
}

impl<B, P> crate::router::Handler for ForeignAPIHandlerV2<B, P>
where
	B: BlockChain + 'static,
	P: PoolAdapter + 'static,
{
	fn post(&self, req: Request<Incoming>) -> ResponseFuture {
		let api = Foreign::new(
			self.chain.clone(),
			self.tx_pool.clone(),
			self.sync_state.clone(),
		);

		Box::pin(rpc_response(req, move |val| {
			(&api as &dyn ForeignRpc).handle_request(val)
		}))
	}

	fn options(&self, _req: Request<Incoming>) -> ResponseFuture {
		Box::pin(async { Ok(create_ok_response("{}")) })
	}
}

async fn rpc_response(
	req: Request<Incoming>,
	handle: impl FnOnce(serde_json::Value) -> MaybeReply + Send + 'static,
) -> Result<Response<ApiBody>, hyper::Error> {
	let val = match parse_body::<serde_json::Value>(req).await {
		Ok(val) => val,
		Err(e) => {
			error!("Request Error: {:?}", e);
			return Ok(create_error_response(e));
		}
	};
	let reply = match run_rpc(val, handle).await {
		Ok(reply) => reply,
		Err(e) => return Ok(create_error_response(Error::Internal(e.to_string()))),
	};
	// Since it's http, we need to return something. We return [] because jsonrpc
	// clients will parse it as an empty batch response
	Ok(json_response_pretty(
		&reply.as_option().unwrap_or_else(|| serde_json::json!([])),
	))
}

async fn run_rpc(
	val: serde_json::Value,
	handle: impl FnOnce(serde_json::Value) -> MaybeReply + Send + 'static,
) -> Result<MaybeReply, tokio::task::JoinError> {
	let Ok(permit) = RPC_REQUESTS.try_acquire() else {
		return Ok(BusyHandler.handle_request(val));
	};
	tokio::task::spawn_blocking(move || {
		// Keep the permit until work ends, even after disconnect
		let _permit = permit;
		handle(val)
	})
	.await
}

struct BusyHandler;

impl Handler for BusyHandler {
	fn handle(&self, _: &str, _: Params) -> Result<serde_json::Value, easy_jsonrpc_mw::Error> {
		Err(easy_jsonrpc_mw::Error {
			code: easy_jsonrpc_mw::ErrorCode::ServerError(-32001),
			message: "Node is busy, try again later".into(),
			data: None,
		})
	}
}

// pretty-printed version of above
fn json_response_pretty<T>(s: &T) -> Response<ApiBody>
where
	T: Serialize,
{
	match serde_json::to_string_pretty(s) {
		Ok(json) => response(StatusCode::OK, Full::from(json).boxed()),
		Err(_) => response(StatusCode::INTERNAL_SERVER_ERROR, Full::from("").boxed()),
	}
}

fn create_error_response(e: Error) -> Response<ApiBody> {
	Response::builder()
		.status(StatusCode::INTERNAL_SERVER_ERROR)
		.header("access-control-allow-origin", "*")
		.header(
			"access-control-allow-headers",
			"Content-Type, Authorization",
		)
		.body(Full::from(format!("{}", e)).boxed())
		.unwrap()
}

fn create_ok_response(json: &str) -> Response<ApiBody> {
	Response::builder()
		.status(StatusCode::OK)
		.header("access-control-allow-origin", "*")
		.header(
			"access-control-allow-headers",
			"Content-Type, Authorization",
		)
		.header(hyper::header::CONTENT_TYPE, "application/json")
		.body(Full::from(json.to_string()).boxed())
		.unwrap()
}

/// Build a new hyper Response with the status code and body provided.
///
/// Whenever the status code is `StatusCode::OK` the text parameter should be
/// valid JSON as the content type header will be set to `application/json'
fn response<T: Into<ApiBody>>(status: StatusCode, text: T) -> Response<ApiBody> {
	let mut builder = Response::builder();

	builder = builder
		.status(status)
		.header("access-control-allow-origin", "*")
		.header(
			"access-control-allow-headers",
			"Content-Type, Authorization",
		);

	if status == StatusCode::OK {
		builder = builder.header(hyper::header::CONTENT_TYPE, "application/json");
	}

	builder.body(text.into()).unwrap()
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[tokio::test]
	async fn rpc_permit_after_cancellation() {
		use tokio::sync::oneshot;
		use tokio::time::{timeout, Duration};

		let _reserved = RPC_REQUESTS.try_acquire_many(255).unwrap();
		let (started, running) = oneshot::channel();
		let (finish, wait) = oneshot::channel();
		let task = tokio::spawn(run_rpc(json!({}), move |_| {
			started.send(()).unwrap();
			wait.blocking_recv().unwrap();
			MaybeReply::DontReply
		}));

		timeout(Duration::from_secs(5), async {
			running.await.unwrap();
			task.abort();
			assert!(matches!(task.await, Err(e) if e.is_cancelled()));
			let req = json!({"jsonrpc":"2.0", "id":1, "method":"get_tip"});
			let reply = run_rpc(req, |_| unreachable!()).await.unwrap();
			assert_eq!(reply.as_option().unwrap()["error"]["code"], -32001);
			finish.send(()).unwrap();
			let _permit = RPC_REQUESTS.acquire().await.unwrap();
		})
		.await
		.unwrap();
	}

	#[test]
	fn busy_batch() {
		let reply = BusyHandler.handle_request(json!([
			{"jsonrpc":"2.0", "id":1, "method":"get_tip"},
			{"jsonrpc":"2.0", "id":"status", "method":"get_status"},
			{"jsonrpc":"2.0", "method":"get_block"}
		]));
		assert_eq!(
			reply.as_option().unwrap(),
			json!([
				{"jsonrpc":"2.0", "id":1, "error":{"code":-32001, "message":"Node is busy, try again later"}},
				{"jsonrpc":"2.0", "id":"status", "error":{"code":-32001, "message":"Node is busy, try again later"}}
			])
		);
	}
}
