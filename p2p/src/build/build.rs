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

//! Build hooks to spit out version info

use std::path::Path;

fn watch_revision() -> Result<(), git2::Error> {
	let repo = git2::Repository::discover(".")?;
	let watch = |path: &Path| println!("cargo:rerun-if-changed={}", path.display());

	// Worktrees have their own HEAD
	let git = Path::new("../.git");
	if git.is_file() {
		watch(git);
	}
	let dir = if git.is_dir() { git } else { repo.path() };
	watch(&dir.join("HEAD"));

	if let Some(name) = repo.find_reference("HEAD")?.symbolic_target()? {
		let common = repo.commondir();
		let branch = common.join(name);
		if branch.is_file() {
			watch(&branch);
		} else {
			// A commit on a packed branch creates a loose ref
			watch(&common.join("packed-refs"));
			watch(&common.join("refs/heads"));
		}
	}
	Ok(())
}

fn main() {
	// Release archives may not contain Git metadata
	let _ = watch_revision();

	// build and versioning information
	let _ = built::write_built_file();
}
