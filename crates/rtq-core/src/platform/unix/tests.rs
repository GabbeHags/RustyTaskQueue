use std::process::Stdio;

use proptest::prelude::*;

use super::*;
use crate::testing::Folder;

fn mode(folder: &Path) -> u32 {
    fs::metadata(folder).unwrap().permissions().mode() & 0o7777
}

fn printed(line: &str) -> String {
    let out = shell_command(line).stdin(Stdio::null()).output().unwrap();
    assert!(out.status.success(), "{line:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn a_shell_line_is_run_by_sh() {
    assert_eq!(printed("x=1; echo $x && echo two | tr t T"), "1\nTwo\n");
}

#[test]
fn names_and_paths_are_told_apart_by_their_case() {
    assert!(same_name("Path", "Path"));
    assert!(!same_name("Path", "PATH"));
    assert_eq!(name_key("Path"), "Path");
    assert_eq!(path_key("/A/b".into()), "/A/b");
    assert!(same_folder_name("Src", "Src"));
    assert!(!same_folder_name("Src", "src"));
}

#[test]
fn a_folder_is_left_to_its_owner_alone() {
    let folder = Folder::new();
    let folder = folder.path();
    fs::set_permissions(folder, fs::Permissions::from_mode(0o777)).unwrap();
    keep_private(folder).unwrap();
    assert_eq!(mode(folder), 0o700);
}

#[test]
fn the_separators_of_a_windows_script_line_are_changed() {
    assert_eq!(
        with_native_separators(r"call a\b\c.cmd /x"),
        "call a/b/c.cmd /x"
    );
}

#[test]
fn a_missing_folder_cannot_be_kept_private() {
    let folder = Folder::new();
    assert!(keep_private(&folder.path().join("gone")).is_err());
}

#[cfg(not(target_os = "macos"))]
#[test]
fn addresses_are_opened_with_xdg_open() {
    assert_eq!(url_opener().get_program(), "xdg-open");
}

mod properties {
    use super::*;

    proptest! {
        #[test]
        fn a_folder_ends_up_open_to_its_owner_alone(before in 0..0o1000u32) {
            let folder = Folder::new();
            let folder = folder.path();
            fs::set_permissions(folder, fs::Permissions::from_mode(before)).unwrap();
            keep_private(folder).unwrap();
            let after = mode(folder);
            prop_assert_eq!(after, 0o700);
        }

        #[test]
        fn a_quoted_word_of_a_shell_line_is_kept_as_it_is(word in "[^'\0]{0,20}") {
            prop_assert_eq!(printed(&format!("printf %s '{word}'")), word);
        }

        #[test]
        fn only_the_separators_of_a_script_line_change(line in "\\PC{0,30}") {
            let native = with_native_separators(&line);
            prop_assert!(!native.contains('\\'));
            prop_assert_eq!(native, line.split('\\').collect::<Vec<_>>().join("/"));
        }
    }
}

#[test]
fn a_downloaded_file_can_be_run_by_all_and_changed_by_its_owner_alone() {
    let folder = Folder::new();
    let file = folder.write("rtq", "");
    make_executable(&file).unwrap();
    assert_eq!(mode(&file), 0o755);
}
