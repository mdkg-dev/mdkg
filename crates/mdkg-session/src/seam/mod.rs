//! The harness seam's process facts (edd-01a1a454, "The seam"):
//! the kernel's [process reads](procs), a live turn's
//! record, its `starting` and `spawned` steps and the gate that
//! names its process ([`live`]); and what a live turn's process is doing
//! now ([`classify`]). The seam's other operations (admit, output, import,
//! end) and the orphan sweep stay with the launcher.

pub mod classify;
pub mod live;
pub mod procs;
