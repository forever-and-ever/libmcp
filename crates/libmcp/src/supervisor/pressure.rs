//! Only the public reader may wait for a mailbox slot. Worker events and
//! timers must stay consumable while a worker is writing its own output.
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

/// Keep the whole FIFO flushable, plus one public frame. The initialized
/// notification is the largest burst: the notification and a catalog request.
#[cfg_attr(verus_keep_ghost, verus_spec(out =>
    ensures
        #![verifier::proof_note("The smallest intake window leaves the whole FIFO flushable even after the handshake pair")]
        (out is Some) == (queued as int + 2 <= capacity),
        out is Some ==> out->Some_0 == queued as int + 2 && out->Some_0 <= capacity,
))]
pub(super) const fn window(queued: usize, capacity: usize) -> Option<usize> {
    if queued <= capacity && capacity - queued >= 2 {
        Some(queued + 2)
    } else {
        None
    }
}

/// The host is the sole sender. Only the receiver can change free space
/// between this check and a nonblocking enqueue, and only by increasing it.
#[cfg_attr(verus_keep_ghost, verus_spec(out =>
    ensures
        #![verifier::proof_note("A write can never spend space owed to another frame")]
        out == (free as int - 1 >= queued),
))]
pub(super) const fn permits(free: usize, queued: usize) -> bool {
    free > queued
}
