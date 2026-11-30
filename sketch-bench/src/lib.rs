//! `sketch-bench` — the sketches themselves: the wrapped implementations, their
//! per-algorithm construction parameters, and the registry that resolves
//! `("hyperloglog-hip", "asap_sketchlib")` to one. A bundle, not a framework. See `docs/sketch-bench.md`.

/// The per-algorithm construction parameter vocabularies.
pub mod params;
/// Which sketches are registered, what each supports, and how a request
/// resolves to one.
pub mod registry;
/// What a frontend asks for, as one value.
pub mod request;
pub mod rows;
/// One directory per algorithm, one file per library.
pub mod wrappers;
