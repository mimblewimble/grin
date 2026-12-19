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

use std::fs;
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

#[cfg(windows)]
use windows_permissions::{
	constants::{AccessRights, SeObjectType::SE_FILE_OBJECT, SecurityInformation},
	utilities::current_process_sid,
	wrappers::{
		ConvertStringSecurityDescriptorToSecurityDescriptor as parse_descriptor,
		SetNamedSecurityInfo, SetSecurityInfo,
	},
	LocalBox, SecurityDescriptor, Sid,
};

/// Delete a directory or file
pub fn delete(path_buf: PathBuf) -> io::Result<()> {
	if path_buf.is_dir() {
		fs::remove_dir_all(path_buf)
	} else if path_buf.is_file() {
		fs::remove_file(path_buf)
	} else {
		Ok(())
	}
}

/// Copy directory, create destination if needed
pub fn copy_dir_to(src: &Path, dst: &Path) -> io::Result<u64> {
	let mut counter = 0u64;
	if !dst.is_dir() {
		fs::create_dir(dst)?
	}

	for entry_result in src.read_dir()? {
		let entry = entry_result?;
		let file_type = entry.file_type()?;
		let count = copy_to(&entry.path(), file_type, &dst.join(entry.file_name()))?;
		counter += count;
	}
	Ok(counter)
}

/// List directory
pub fn list_files(path: &Path) -> Vec<PathBuf> {
	WalkDir::new(path)
		.sort_by(|a, b| a.path().cmp(b.path()))
		.min_depth(1)
		.into_iter()
		.filter_map(|x| x.ok())
		.filter(|x| x.file_type().is_file())
		.filter_map(|x| x.path().strip_prefix(path).map(|x| x.to_path_buf()).ok())
		.collect()
}

fn copy_to(src: &Path, src_type: fs::FileType, dst: &Path) -> io::Result<u64> {
	if src_type.is_file() {
		fs::copy(src, dst)
	} else if src_type.is_dir() {
		copy_dir_to(src, dst)
	} else {
		Err(io::Error::other(format!(
			"Could not copy: {}",
			src.display()
		)))
	}
}

/// Retrieve first line from file
pub fn get_first_line(file_path: Option<String>) -> Option<String> {
	file_path.and_then(|path| match fs::File::open(path) {
		Ok(file) => {
			let buf_reader = io::BufReader::new(file);
			let mut lines_iter = buf_reader.lines().map(|l| l.unwrap());
			lines_iter.next()
		}
		Err(_) => None,
	})
}

#[cfg(windows)]
fn file_permissions(user: &Sid) -> io::Result<LocalBox<SecurityDescriptor>> {
	// D = DACL, A = allow, FR = read, FW = write
	parse_descriptor(&format!("D:(A;;FRFW;;;{user})"))
}

/// Create a new file with owner permissions
#[cfg(not(windows))]
pub fn create_private_file(path: &Path) -> io::Result<fs::File> {
	#[cfg(unix)]
	use std::os::unix::fs::OpenOptionsExt;

	let mut options = fs::File::options();
	#[cfg(unix)]
	options.mode(0o600);
	options.write(true).create_new(true).open(path)
}

/// Create a new file and restrict access before writing
#[cfg(windows)]
pub fn create_private_file(path: &Path) -> io::Result<fs::File> {
	use std::os::windows::fs::OpenOptionsExt;

	let user = current_process_sid()?;
	let sd = file_permissions(&user)?;
	let info = SecurityInformation::Dacl | SecurityInformation::ProtectedDacl;
	let acl = sd.dacl().ok_or_else(|| io::Error::other("Missing DACL"))?;
	let access = AccessRights::GenericWrite | AccessRights::WriteDac;
	// Keep the file exclusive until its permissions are set
	let mut file = fs::File::options()
		.write(true)
		.create_new(true)
		.access_mode(access.bits())
		.share_mode(0)
		.open(path)?;
	SetSecurityInfo(&mut file, SE_FILE_OBJECT, info, None, None, Some(acl), None)?;
	Ok(file)
}

/// Set owner permissions recursively
/// Reject a symlink in the last root component and skip nested symlinks
/// Ignore vanished children and return the first error after the walk
pub fn set_owner_permissions(path: &Path) -> io::Result<()> {
	#[cfg(windows)]
	let (dir, file, info) = {
		let user = current_process_sid()?;
		// Replace the DACL and disable inheritance from the parent
		let info = SecurityInformation::Dacl | SecurityInformation::ProtectedDacl;
		let file = file_permissions(&user)?;
		// CI = subfolders, OI = files, IO = inherit only, FA = full access
		let folders = format!("(A;CI;FA;;;{user})");
		let files = format!("(A;OIIO;FRFW;;;{user})");
		let dir = parse_descriptor(&format!("D:{folders}{files}"))?;
		(dir, file, info)
	};

	walk_permissions(path, |path, metadata| {
		let kind = metadata.file_type();
		#[cfg(windows)]
		{
			let sd = if kind.is_dir() { &dir } else { &file };
			let acl = sd.dacl().ok_or_else(|| io::Error::other("Missing DACL"))?;
			SetNamedSecurityInfo(path, SE_FILE_OBJECT, info, None, None, Some(acl), None)?;
		}
		#[cfg(unix)]
		if kind.is_dir() || kind.is_file() {
			use std::os::unix::fs::PermissionsExt;

			let (mode, target) = owner_modes(metadata);
			if mode != target {
				fs::set_permissions(path, fs::Permissions::from_mode(target))?;
			}
		}
		Ok(())
	})
}

fn walk_permissions(
	root: &Path,
	mut apply: impl FnMut(&Path, &fs::Metadata) -> io::Result<()>,
) -> io::Result<()> {
	// Check the root symlink without trailing `/` or `/.`
	let trimmed = root.components().as_path();
	let mut first_error = None;
	let mut pending = vec![trimmed.to_path_buf()];
	while let Some(path) = pending.pop() {
		let mut record = |err: io::Error| {
			if path == root {
				first_error.get_or_insert(err);
			} else if err.kind() != io::ErrorKind::NotFound {
				first_error.get_or_insert_with(|| {
					io::Error::new(err.kind(), format!("{}: {err}", path.display()))
				});
			}
		};
		let Ok(metadata) = path.symlink_metadata().map_err(&mut record) else {
			continue;
		};
		if metadata.is_symlink() {
			if path == root {
				return Err(io::Error::other("Cannot set permissions on a symlink"));
			}
			continue;
		}

		if path == root && !metadata.is_dir() && trimmed.as_os_str() != root.as_os_str() {
			return Err(io::ErrorKind::NotADirectory.into());
		}

		// Fix directory permissions before read_dir opens it
		if let Err(err) = apply(&path, &metadata) {
			record(err);
		}
		if metadata.is_dir() {
			let Ok(entries) = path.read_dir().map_err(&mut record) else {
				continue;
			};
			for entry in entries {
				match entry {
					Ok(entry) => pending.push(entry.path()),
					Err(err) => record(err),
				}
			}
		}
	}
	first_error.map_or(Ok(()), Err)
}

#[cfg(unix)]
fn owner_modes(metadata: &fs::Metadata) -> (u32, u32) {
	use std::os::unix::fs::PermissionsExt;

	let mode = metadata.permissions().mode() & 0o7777;
	let target = if metadata.is_dir() {
		0o700
	} else {
		// Keep the owner's write bit (0600 or 0400)
		0o400 | (mode & 0o200)
	};
	(mode, target)
}

/// Check owner permissions on a single Unix path, following symlinks
#[cfg(unix)]
pub fn has_owner_permissions(path: &Path) -> io::Result<bool> {
	let (mode, target) = owner_modes(&fs::metadata(path)?);
	Ok(mode == target)
}

#[test]
fn permission_errors() -> io::Result<()> {
	use io::ErrorKind::{NotFound, PermissionDenied};

	let tmp = tempfile::tempdir()?;
	let dir = tmp.path().to_path_buf();
	for name in ["a", "b", "c"] {
		fs::File::create(dir.join(name))?;
	}

	let mut errors = [NotFound, PermissionDenied, io::ErrorKind::Other].into_iter();
	let err = walk_permissions(&dir, |_, metadata| {
		if metadata.is_dir() {
			return Ok(());
		}
		Err(errors.next().unwrap().into())
	})
	.unwrap_err();
	assert_eq!(errors.len(), 0);
	assert_eq!(err.kind(), PermissionDenied);
	assert!(err.to_string().contains(&dir.display().to_string()));
	tmp.close()?;
	let err = set_owner_permissions(&dir).unwrap_err();
	assert_eq!(err.kind(), NotFound);
	assert!(err.raw_os_error().is_some());
	assert!(!err.to_string().contains(&dir.display().to_string()));
	Ok(())
}

#[cfg(any(unix, windows))]
#[test]
fn permission_symlinks() -> io::Result<()> {
	#[cfg(unix)]
	use std::os::unix::fs::symlink;
	#[cfg(windows)]
	use std::os::windows::fs::symlink_dir as symlink;

	let dir = tempfile::tempdir()?;
	let link = dir.path().join("link");
	let target = dir.path().join("target");
	fs::create_dir(&target)?;
	match symlink(&target, &link) {
		Ok(()) => (),
		#[cfg(windows)]
		Err(e) if e.raw_os_error() == Some(1314) => return Ok(()), // No symlink privilege
		Err(e) => return Err(e),
	}

	for path in [&link, &link.join(""), &link.join(".")] {
		assert!(set_owner_permissions(path).is_err());
	}

	walk_permissions(dir.path(), |path, _| {
		assert_ne!(path, link);
		Ok(())
	})
}
