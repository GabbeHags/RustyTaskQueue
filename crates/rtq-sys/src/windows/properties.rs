use std::process::Stdio;

use proptest::prelude::*;

use super::tests::exit_of;
use super::*;

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 16,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn a_tree_shows_each_process_with_its_command_line(words in "[a-z]{1,8}( [a-z]{1,8}){0,3}") {
        let mut command = Command::new("cmd");
        command
            .args(["/d", "/c", &format!("set /p x= & rem {words}")])
            .stdin(Stdio::piped())
            .stdout(Stdio::null());
        let (mut child, tree) = ProcessTree::spawn(&mut command).unwrap();
        let line = command_line(child.id());
        let listed = tree.processes(&[]).iter().any(|p| p.pid == child.id());
        tree.kill();
        exit_of(&mut child);
        // Nothing of the buffer it is read into comes along.
        prop_assert!(line.is_some_and(|line| line.contains(&words) && !line.contains('\0')));
        prop_assert!(listed);
    }

    #[test]
    fn keeps_every_bit_of_every_flag(flags in prop::collection::vec(any::<u32>(), 0..6)) {
        let all = union(&flags);
        for bit in 0..32 {
            let set = flags.iter().any(|flag| flag >> bit & 1 == 1);
            prop_assert_eq!(all >> bit & 1 == 1, set);
        }
    }
}
