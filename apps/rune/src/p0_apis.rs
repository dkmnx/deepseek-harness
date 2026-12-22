//! Compile-time checks for the Rune APIs the client depends on.
//!
//! Nothing here runs. A missing type or changed signature fails the build before a
//! later module calls it.

#![allow(dead_code)]

use std::borrow::Cow;

use rune::{El, LiveText, TextEdit, TextStyle, credentials, prefs, text_input};

use crate::host::DshState;

/// Asserts a type exists without constructing it.
fn assert_type<T>() {}

/// Checks `LiveText`, `text_input`, `on_submit`, `Prefs`, and `Credentials`.
fn assert_text_apis(edit: &TextEdit) -> El {
  assert_type::<LiveText>();
  assert_type::<prefs::Prefs>();
  assert_type::<credentials::Credentials>();
  text_input(edit, TextStyle::new(13.0, 440.0))
    .on_submit(|_s: &mut DshState, _tx: &mut rune::Tx| {})
}

/// Checks the `virtual_rows` builder the session list will use.
fn assert_virtual_rows() -> El {
  rune::col().virtual_rows(
    1usize,
    20.0f32,
    |_s: &DshState, index: usize| Cow::Owned(index.to_string()),
    |_s: &DshState, _index: usize| rune::spacer(),
  )
}
