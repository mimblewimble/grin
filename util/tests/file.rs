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

use grin_util as util;

use self::util::file;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

#[test]
fn copy_dir() {
	let root = Path::new("./target/tmp2");
	fs::create_dir_all(root.join("./original/sub")).unwrap();
	fs::create_dir_all(root.join("./original/sub2")).unwrap();
	write_files("original".to_string(), root).unwrap();
	let original_path = Path::new("./target/tmp2/original");
	let copy_path = Path::new("./target/tmp2/copy");
	file::copy_dir_to(original_path, copy_path).unwrap();
	let original_files = file::list_files(Path::new("./target/tmp2/original"));
	let copied_files = file::list_files(Path::new("./target/tmp2/copy"));
	assert_eq!(original_files, copied_files);
	fs::remove_dir_all(root).unwrap();
}

fn write_files(dir_name: String, root: &Path) -> io::Result<()> {
	let mut file = File::create(root.join(dir_name.clone() + "/foo.txt"))?;
	file.write_all(b"Hello, world!")?;
	let mut file = File::create(root.join(dir_name.clone() + "/bar.txt"))?;
	file.write_all(b"Goodbye, world!")?;
	let mut file = File::create(root.join(dir_name + "/sub/lorem"))?;
	file.write_all(b"Lorem ipsum dolor sit amet, consectetur adipiscing elit")?;
	Ok(())
}

#[cfg(windows)]
#[test]
fn owner_permissions() -> io::Result<()> {
	use windows_permissions::{
		constants::{AccessRights, AceFlags, SeObjectType::SE_FILE_OBJECT, SecurityInformation},
		utilities::current_process_sid,
		wrappers::{
			ConvertStringSecurityDescriptorToSecurityDescriptor as parse_descriptor,
			GetNamedSecurityInfo, SetNamedSecurityInfo,
		},
	};

	let dir = std::env::temp_dir().join(format!("grin-acl-{}", std::process::id()));
	fs::create_dir(&dir)?;
	let secret = dir.join("secret");
	file::create_private_file(&secret)?.write_all(b"test")?;
	assert!(file::create_private_file(&secret).is_err());
	assert_eq!(fs::read(&secret)?, b"test");

	let secret_link = dir.join("secret.link");
	match std::os::windows::fs::symlink_file(&secret, &secret_link) {
		Ok(()) => {
			assert!(file::set_owner_permissions(&secret_link).is_err());
			fs::remove_file(secret_link)?;
		}
		Err(e) if e.raw_os_error() == Some(1314) => eprintln!("Symlink privilege missing"),
		Err(e) => return Err(e),
	}

	let user = current_process_sid()?;
	let info = SecurityInformation::Dacl;
	let initial = GetNamedSecurityInfo(&secret, SE_FILE_OBJECT, info)?;
	let initial_acl = initial.dacl().unwrap();
	assert_eq!(initial_acl.len(), 1);
	assert_eq!(initial_acl.get_ace(0).unwrap().sid(), Some(&*user));

	let owner_access = format!("(A;;FRFW;;;{user})");
	// WD = Everyone
	let everyone_read = "(A;;FR;;;WD)";
	let shared = parse_descriptor(&format!("D:{owner_access}{everyone_read}"))?;
	let acl = shared.dacl().unwrap();
	SetNamedSecurityInfo(&secret, SE_FILE_OBJECT, info, None, None, Some(acl), None)?;

	file::set_owner_permissions(&dir)?;

	let subdir = dir.join("subdir");
	fs::create_dir(&subdir)?;
	let child = subdir.join("new");
	File::create(&child)?;
	for (path, inherited) in [(&secret, false), (&child, true)] {
		let sd = GetNamedSecurityInfo(path, SE_FILE_OBJECT, info)?;
		let acl = sd.dacl().unwrap();
		assert_eq!(acl.len(), 1);
		let ace = acl.get_ace(0).unwrap();
		assert_eq!(ace.sid(), Some(&*user));
		assert_eq!(
			ace.mask(),
			AccessRights::FileGenericRead | AccessRights::FileGenericWrite
		);
		assert_eq!(ace.flags().contains(AceFlags::Inherited), inherited);
	}
	fs::remove_dir_all(dir)
}

#[cfg(unix)]
#[test]
fn owner_permissions() -> io::Result<()> {
	use std::os::unix::fs::{symlink, PermissionsExt};

	let root = std::env::temp_dir().join(format!("grin-mode-{}", std::process::id()));
	fs::create_dir(&root)?;
	let dir = root.join("dir");
	let sub = dir.join("sub");
	fs::create_dir_all(&sub)?;
	let data = sub.join("data");
	let secret = dir.join("secret");
	let outside = root.join("outside");
	for (path, mode) in [(&data, 0o644), (&secret, 0o440), (&outside, 0o644)] {
		File::create(path)?.set_permissions(fs::Permissions::from_mode(mode))?;
	}
	fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
	// No read access to subdir
	fs::set_permissions(&sub, fs::Permissions::from_mode(0o300))?;
	let link = dir.join("link");
	symlink(&outside, &link)?;

	file::set_owner_permissions(&dir)?;
	let mode = |path| fs::metadata(path).map(|m| m.permissions().mode() & 0o7777);
	assert_eq!(mode(&sub)?, 0o700);
	assert_eq!(mode(&data)?, 0o600);
	assert_eq!(mode(&secret)?, 0o400);
	assert_eq!(mode(&outside)?, 0o644);
	assert!(file::set_owner_permissions(&link).is_err());
	fs::remove_dir_all(root)
}
