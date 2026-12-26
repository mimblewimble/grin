// Copyright 2026 The Grin Developers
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

//! Command-line interface for the Grin node.

use clap::{App, Arg, SubCommand};

pub fn cli() -> App<'static, 'static> {
	App::new("grin")
		.about("Lightweight implementation of the Mimblewimble protocol.")
		.author("The Grin Team")
		.arg(
			Arg::with_name("testnet")
				.long("testnet")
				.help("Run grin against the Testnet (as opposed to mainnet)"),
		)
		.arg(Arg::with_name("usernet").long("usernet").help(
			"Run grin as a local-only network. Doesn't block peer connections \
			 but will not connect to any peer or seed",
		))
		.arg(Arg::with_name("no-tui").long("no-tui").help(
			"Disable the interactive TUI ignoring configuration \
			 file value (force log-only mode)",
		))
		.subcommand(SubCommand::with_name("clean").about("Clean Grin chain data"))
		.subcommand(server())
		.subcommand(client())
		.subcommand(seedcheck())
}

fn server() -> App<'static, 'static> {
	SubCommand::with_name("server")
		.about("Control the Grin server")
		.arg(
			Arg::with_name("config_file")
				.short("c")
				.long("config_file")
				.takes_value(true)
				.help("Path to a grin-server.toml configuration file"),
		)
		.arg(
			Arg::with_name("port")
				.short("p")
				.long("port")
				.takes_value(true)
				.help("Port to start the P2P server on"),
		)
		.arg(
			Arg::with_name("api_port")
				.short("a")
				.long("api_port")
				.takes_value(true)
				.help("Port on which to start the api server (e.g. transaction pool api)"),
		)
		.arg(
			Arg::with_name("seed")
				.short("s")
				.long("seed")
				.takes_value(true)
				.help("Override seed node(s) to connect to"),
		)
		.arg(
			Arg::with_name("wallet_url")
				.short("w")
				.long("wallet_url")
				.takes_value(true)
				.help("The wallet listener to which mining rewards will be sent"),
		)
		.subcommand(
			SubCommand::with_name("config")
				.about("Generate a configuration grin-server.toml file in the current directory"),
		)
		.subcommand(SubCommand::with_name("run").about("Run the Grin server in this console"))
}

fn client() -> App<'static, 'static> {
	let peer = Arg::with_name("peer")
		.short("p")
		.long("peer")
		.takes_value(true)
		.required(true)
		.help("Peer ip and port (e.g. 10.12.12.13:13414)");
	SubCommand::with_name("client")
		.about("Communicates with the Grin server")
		.subcommand(SubCommand::with_name("status").about("Current status of the Grin chain"))
		.subcommand(
			SubCommand::with_name("miningstatus")
				.about("Current stratum mining status and connected workers"),
		)
		.subcommand(
			SubCommand::with_name("listconnectedpeers")
				.about("Print a list of currently connected peers"),
		)
		.subcommand(SubCommand::with_name("ban").about("Ban peer").arg(&peer))
		.subcommand(SubCommand::with_name("unban").about("Unban peer").arg(peer))
		.subcommand(
			SubCommand::with_name("resetchainhead")
				.about("Resets the local chain head")
				.arg(
					Arg::with_name("hash")
						.required(true)
						.help("The header hash to reset to"),
				),
		)
		.subcommand(
			SubCommand::with_name("verify-chain")
				.about("Trigger a verication of the rangeproofs, kernel signatures and excesses.")
				.arg(Arg::with_name("fast").short("f").long("fast").help(
					"if present, will skip verification of rangeproofs, \
					 kernel signatures and will only validate the sum of kernel excesses.",
				)),
		)
		.subcommand(
			SubCommand::with_name("invalidateheader")
				.about("Adds header hash to denylist")
				.arg(
					Arg::with_name("hash")
						.required(true)
						.help("The header hash to invalidate"),
				),
		)
}

fn seedcheck() -> App<'static, 'static> {
	SubCommand::with_name("seedcheck")
		.about("Check the health of seed nodes")
		.arg(
			Arg::with_name("testnet")
				.long("testnet")
				.help("Run seed check against Testnet (as opposed to Mainnet)"),
		)
		.arg(
			Arg::with_name("output")
				.long("output")
				.takes_value(true)
				.help("Output file to write the results to"),
		)
		.arg(
			Arg::with_name("seed")
				.long("seed")
				.takes_value(true)
				.help("DNS seed hostname to check instead of the default seed list"),
		)
}

#[cfg(test)]
mod tests {
	use super::cli;
	use clap::ErrorKind;

	#[test]
	fn server_options_and_network_flags() {
		let args = cli()
			.get_matches_from_safe([
				"grin",
				"--usernet",
				"--no-tui",
				"server",
				"-c",
				"test.toml",
				"-p",
				"3414",
				"-a",
				"3413",
				"--seed",
				"localhost",
				"--wallet_url",
				"http://localhost:3415",
				"run",
			])
			.unwrap();
		assert!(args.is_present("usernet"));
		assert!(args.is_present("no-tui"));
		let server = args.subcommand_matches("server").unwrap();
		assert_eq!(server.value_of("config_file"), Some("test.toml"));
		assert_eq!(server.value_of("port"), Some("3414"));
		assert_eq!(server.value_of("api_port"), Some("3413"));
		assert_eq!(server.value_of("seed"), Some("localhost"));
		assert_eq!(server.value_of("wallet_url"), Some("http://localhost:3415"));
		assert_eq!(server.subcommand_name(), Some("run"));
	}

	#[test]
	fn client_requires_peer_or_hash() {
		for command in ["ban", "unban", "resetchainhead", "invalidateheader"] {
			let err = cli()
				.get_matches_from_safe(["grin", "client", command])
				.unwrap_err();
			assert_eq!(err.kind, ErrorKind::MissingRequiredArgument);
		}
	}

	#[test]
	fn seedcheck_accepts_its_own_testnet_flag() {
		let args = cli()
			.get_matches_from_safe(["grin", "seedcheck", "--testnet", "--output", "results.json"])
			.unwrap();
		assert!(!args.is_present("testnet"));
		let seedcheck = args.subcommand_matches("seedcheck").unwrap();
		assert!(seedcheck.is_present("testnet"));
		assert_eq!(seedcheck.value_of("output"), Some("results.json"));
	}
}
