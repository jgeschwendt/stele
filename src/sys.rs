//! The engine's one unsafe surface: the SIGPIPE disposition `main` restores, and the libyaml
//! event loop `parse` holds a block body to the §2.2 subset with. Both are safe functions.
#![expect(
    unsafe_code,
    reason = "std cannot reset SIGPIPE; unsafe-libyaml is a C port with a raw-pointer API"
)]

#[cfg(unix)]
unsafe extern "C" {
    fn signal(signum: i32, handler: usize) -> usize;
}

/// What [`first_refusal`] reads of one libyaml event.
#[derive(Debug)]
#[non_exhaustive]
pub enum Event<'a> {
    /// An alias (`*name`).
    Alias,
    /// The end of a mapping or sequence.
    Close,
    /// The start of a mapping or sequence.
    Open,
    /// A scalar's bytes.
    Scalar(&'a [u8]),
}

/// Restore SIGPIPE's default disposition: Rust ignores it, so a reader closing early
/// (`stele root | head`) would panic in `println!` → exit 3. SIGPIPE is 13 on every shipped
/// target; with `SIG_DFL` the process ends quietly by the signal, like any Unix filter (§5.3).
#[cfg(unix)]
pub fn sigpipe_default() {
    // SAFETY: `signal` is libc's, linked by std; 13 is a valid signal number and 0 is `SIG_DFL`.
    let _previous = unsafe { signal(13, 0) };
}

/// Restore SIGPIPE's default disposition; there is none to restore off Unix.
#[cfg(not(unix))]
pub const fn sigpipe_default() {}

/// Feed `body`'s libyaml events to `visit` until it refuses one, returning that refusal with
/// the event's 0-based body line; `None` once the stream ends or its syntax fails. libyaml is
/// the parser `serde_yaml_ng` runs on, so both read the same events.
pub fn first_refusal(
    body: &str,
    mut visit: impl FnMut(Event<'_>) -> Option<String>,
) -> Option<(usize, String)> {
    use std::mem::MaybeUninit;
    use unsafe_libyaml::{
        YAML_ALIAS_EVENT, YAML_MAPPING_END_EVENT, YAML_MAPPING_START_EVENT, YAML_SCALAR_EVENT,
        YAML_SEQUENCE_END_EVENT, YAML_SEQUENCE_START_EVENT, YAML_STREAM_END_EVENT,
        yaml_event_delete, yaml_event_t, yaml_parser_delete, yaml_parser_initialize,
        yaml_parser_parse, yaml_parser_set_input_string, yaml_parser_t,
    };
    let mut parser = MaybeUninit::<yaml_parser_t>::uninit();
    let mut event = MaybeUninit::<yaml_event_t>::uninit();
    let mut refusal = None;
    // SAFETY: the parser is initialized before use and deleted once; `body` outlives it; an
    // event is read only after a successful parse filled it, and deleted before the next.
    unsafe {
        let parser = parser.as_mut_ptr();
        // It fails only on a null allocation, and unsafe-libyaml's allocator aborts instead.
        assert!(yaml_parser_initialize(parser).ok, "libyaml parser init");
        yaml_parser_set_input_string(parser, body.as_ptr(), body.len() as u64);
        while refusal.is_none() && yaml_parser_parse(parser, event.as_mut_ptr()).ok {
            let ev = &*event.as_ptr();
            let end = ev.type_ == YAML_STREAM_END_EVENT;
            let seen = match ev.type_ {
                YAML_ALIAS_EVENT => Some(Event::Alias),
                YAML_MAPPING_START_EVENT | YAML_SEQUENCE_START_EVENT => Some(Event::Open),
                YAML_MAPPING_END_EVENT | YAML_SEQUENCE_END_EVENT => Some(Event::Close),
                YAML_SCALAR_EVENT => Some(Event::Scalar(std::slice::from_raw_parts(
                    ev.data.scalar.value,
                    ev.data.scalar.length as usize,
                ))),
                _ => None,
            };
            refusal = seen
                .and_then(&mut visit)
                .map(|why| (ev.start_mark.line as usize, why));
            yaml_event_delete(event.as_mut_ptr());
            if end {
                break;
            }
        }
        yaml_parser_delete(parser);
    }
    refusal
}
