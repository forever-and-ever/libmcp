#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

/// Test the combined backlog before adding one frame, without forming the sum.
#[cfg_attr(verus_keep_ghost, verus_spec(out =>
    ensures
        #![verifier::proof_note("Admission is exact even when adding the backlogs would overflow")]
        out == (older as int + waiting as int + 1 <= capacity as int),
))]
pub(super) const fn admits(older: usize, waiting: usize, capacity: usize) -> bool {
    older < capacity && waiting < capacity - older
}
