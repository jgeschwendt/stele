//! The engine's one unsafe surface.
//!
//! The SIGPIPE disposition `main` restores, and the libyaml event loop `parse` holds a block
//! body to the §2.2 subset with. Both are safe functions.
#![expect(
    unsafe_code,
    reason = "std cannot reset SIGPIPE; unsafe-libyaml is a C port with a raw-pointer API"
)]

use std::mem::MaybeUninit;
use std::slice::from_raw_parts;
use unsafe_libyaml::{
    YAML_ALIAS_EVENT, YAML_MAPPING_END_EVENT, YAML_MAPPING_START_EVENT, YAML_SCALAR_EVENT,
    YAML_SEQUENCE_END_EVENT, YAML_SEQUENCE_START_EVENT, YAML_STREAM_END_EVENT, yaml_event_delete,
    yaml_event_t, yaml_parser_delete, yaml_parser_initialize, yaml_parser_parse,
    yaml_parser_set_input_string, yaml_parser_t,
};

#[cfg(unix)]
unsafe extern "C" {
    fn signal(signum: i32, handler: usize) -> usize;
}

/// What [`first_refusal`] reads of one libyaml event.
#[derive(Debug)]
#[non_exhaustive]
pub enum Event<'bytes> {
    /// An alias (`*name`).
    Alias,
    /// The end of a mapping or sequence.
    Close,
    /// The start of a mapping or sequence.
    Open,
    /// A scalar's bytes.
    Scalar(&'bytes [u8]),
}

/// Restore SIGPIPE's default disposition.
///
/// Rust ignores it, so a reader closing early (`stele root | head`) would panic in `println!`
/// → exit 3. SIGPIPE is 13 on every shipped target; with `SIG_DFL` the process ends quietly by
/// the signal, like any Unix filter (§5.3).
#[cfg(unix)]
#[inline]
pub fn sigpipe_default() {
    // SAFETY: `signal` is libc's, linked by std; 13 is a valid signal number and 0 is `SIG_DFL`.
    let _previous = unsafe { signal(13, 0) };
}

/// Restore SIGPIPE's default disposition; there is none to restore off Unix.
#[cfg(not(unix))]
pub const fn sigpipe_default() {}

/// Feed `body`'s libyaml events to `visit` until it refuses one.
///
/// Returns that refusal with the event's 0-based body line; `None` once the stream ends or its
/// syntax fails. libyaml is the parser `serde_yaml_ng` runs on, so both read the same events.
///
/// # Panics
///
/// Only if libyaml's parser fails to initialize, which needs a null allocation.
#[inline]
pub fn first_refusal<Visit: FnMut(Event<'_>) -> Option<String>>(
    body: &str,
    mut visit: Visit,
) -> Option<(usize, String)> {
    let mut parser_slot = MaybeUninit::<yaml_parser_t>::uninit();
    let mut event = MaybeUninit::<yaml_event_t>::uninit();
    let mut refusal = None;
    let parser = parser_slot.as_mut_ptr();
    // SAFETY: the parser is initialized before use and deleted once below.
    let ready = unsafe { yaml_parser_initialize(parser) }.ok;
    // It fails only on a null allocation, and unsafe-libyaml's allocator aborts instead.
    assert!(ready, "libyaml parser init");
    // SAFETY: `body` outlives the parser, which is deleted before this function returns.
    unsafe {
        yaml_parser_set_input_string(
            parser,
            body.as_ptr(),
            u64::try_from(body.len()).unwrap_or(u64::MAX),
        );
    }
    // SAFETY: the parser is initialized; the event is filled by the parse on success.
    while refusal.is_none() && unsafe { yaml_parser_parse(parser, event.as_mut_ptr()) }.ok {
        // SAFETY: a successful parse just filled the event; it is deleted before the next.
        let ev = unsafe { &*event.as_ptr() };
        let end = ev.type_ == YAML_STREAM_END_EVENT;
        #[expect(
            clippy::wildcard_enum_match_arm,
            reason = "yaml_event_type_t is non_exhaustive upstream; only these four shapes are read"
        )]
        let seen = match ev.type_ {
            YAML_ALIAS_EVENT => Some(Event::Alias),
            YAML_MAPPING_START_EVENT | YAML_SEQUENCE_START_EVENT => Some(Event::Open),
            YAML_MAPPING_END_EVENT | YAML_SEQUENCE_END_EVENT => Some(Event::Close),
            YAML_SCALAR_EVENT => {
                // SAFETY: a scalar event's `scalar` arm is the active one.
                let scalar = unsafe { &ev.data.scalar };
                // SAFETY: `value` points at `length` bytes the parser owns until the event is
                // deleted.
                Some(Event::Scalar(unsafe {
                    from_raw_parts(scalar.value, usize::try_from(scalar.length).unwrap_or(0))
                }))
            }
            _ => None,
        };
        refusal = seen.and_then(&mut visit).map(|why| {
            (
                usize::try_from(ev.start_mark.line).unwrap_or(usize::MAX),
                why,
            )
        });
        // SAFETY: the event was filled by the successful parse above and is deleted once.
        unsafe {
            yaml_event_delete(event.as_mut_ptr());
        }
        if end {
            break;
        }
    }
    // SAFETY: the parser was initialized above and is deleted exactly once.
    unsafe {
        yaml_parser_delete(parser);
    }
    refusal
}
