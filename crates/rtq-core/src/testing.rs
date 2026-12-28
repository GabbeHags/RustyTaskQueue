//! Input for the property tests.

use proptest::prelude::*;
use proptest::sample::select;

/// Any text, mostly built from `pieces` that mean something to the parser under
/// test. `any::<String>()` leaves out line breaks and other control characters,
/// and seldom puts together what takes a parser off its usual path.
pub(crate) fn text(pieces: &'static [&'static str]) -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        3 => select(pieces).prop_map(str::to_string),
        1 => any::<char>().prop_map(String::from),
    ];
    proptest::collection::vec(piece, 0..40).prop_map(|pieces| pieces.concat())
}
