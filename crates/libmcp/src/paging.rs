//! Cuts through one immutable, ordered result. Query identity and wire
//! encoding belong to the caller. Changing the limit never changes the cut.
#[cfg(verus_keep_ghost)]
use crate::history;
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

/// A non-stalling, half-open page of a fixed extent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub struct PageSpan {
    start: usize,
    end: usize,
    total: usize,
}

#[cfg(verus_keep_ghost)]
verus! {
impl PageSpan {
    pub closed spec fn lo(self) -> int { self.start as int }
    pub closed spec fn hi(self) -> int { self.end as int }
    pub closed spec fn extent(self) -> int { self.total as int }

    #[verifier::type_invariant]
    spec fn valid(&self) -> bool {
        0 <= self.lo() <= self.hi() <= self.extent()
            && (self.lo() < self.hi() || self.lo() == self.extent())
    }
}

/// The caller keeps the snapshot fixed and follows only emitted offsets.
/// Rows are indexed, so even repeated equal values have a defined position.
pub open spec fn follows(total:int, i:int, page:PageSpan, j:int) -> bool {
    page.extent() == total && i == page.lo() && j == page.hi()
        && 0 <= i <= j <= total && (i < j || i == total)
}

pub proof fn partition<T>(rows: Seq<T>, offsets: Seq<int>, pages: Seq<PageSpan>, n:int)
    requires
        history::trace(offsets, pages,
            |i:int, p:PageSpan, j:int| follows(rows.len() as int, i, p, j)),
        offsets[0] == 0, 0 <= n <= pages.len(),
    ensures
        #![verifier::proof_note("Every continued prefix concatenates to exactly the original rows through its next offset")]
        pages.take(n).fold_left(Seq::<T>::empty(),
            |s:Seq<T>,p:PageSpan| s + rows.subrange(p.lo(),p.hi())) == rows.take(offsets[n]),
{
    let edge = |i:int,p:PageSpan,j:int| follows(rows.len() as int,i,p,j);
    let view = |i:int| rows.take(i);
    let step = |s:Seq<T>,p:PageSpan| s + rows.subrange(p.lo(),p.hi());
    assert forall|i:int,p:PageSpan,j:int| #[trigger] edge(i,p,j)
        implies view(j) == step(view(i),p) by {
        assert(rows.take(j) =~= rows.take(i) + rows.subrange(i,j));
    }
    assert(rows.take(0) =~= Seq::<T>::empty());
    history::refine(offsets,pages,edge,view,step,n);
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl PageSpan {
    /// No cursor can start beyond the result. At the end the page is empty.
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("The largest permitted page advances unless already at the end, even at machine limits")]
            (out is Some) == (start <= total && limit > 0),
            out is Some ==> {
                let p = out->Some_0;
                follows(total as int, start as int, p, p.hi())
                    && p.hi() == vstd::math::min(start as int + limit, total as int)
            },
    ))]
    pub const fn new(total: usize, start: usize, limit: usize) -> Option<Self> {
        if limit == 0 || start > total {
            return None;
        }
        let end = if limit < total - start {
            start + limit
        } else {
            total
        };
        Some(Self { start, end, total })
    }

    /// Inclusive first row.
    #[cfg_attr(verus_keep_ghost, verus_spec(out => ensures out == self.lo(),))]
    pub const fn start(self) -> usize {
        self.start
    }

    /// Exclusive last row.
    #[cfg_attr(verus_keep_ghost, verus_spec(out => ensures out == self.hi(),))]
    pub const fn end(self) -> usize {
        self.end
    }

    /// Resume at the first omitted row if and only if one exists.
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("A continuation always advances to the exact first omitted row")]
            (out is None) == (self.hi() == self.extent()),
            out is Some ==> self.lo() < out->Some_0 == self.hi() < self.extent(),
    ))]
    pub const fn next_offset(self) -> Option<usize> {
        #[cfg(verus_keep_ghost)]
        proof! { use_type_invariant(&self); }
        if self.end < self.total {
            Some(self.end)
        } else {
            None
        }
    }

    /// Extract rows by ownership. Reject a changed extent, never clip it.
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("Selection is the exact ordered subsequence or a refusal on extent mismatch")]
            (out is Some) == (rows@.len() == self.extent()),
            out is Some ==> out->Some_0@ == rows@.subrange(self.lo(),self.hi()),
    ))]
    pub fn select<T>(self, mut rows: Vec<T>) -> Option<Vec<T>> {
        #[cfg(verus_keep_ghost)]
        proof! { use_type_invariant(&self); }
        if rows.len() != self.total {
            return None;
        }
        rows.truncate(self.end);
        if self.start == 0 {
            return Some(rows);
        }
        Some(rows.split_off(self.start))
    }
}

#[cfg(verus_keep_ghost)]
verus! {
pub open spec fn charge(costs:Seq<u64>, n:int) -> nat
    decreases n,
{
    if n <= 0 { 0 } else { charge(costs, n-1) + costs[n-1] as nat }
}

proof fn same_prefix(a:Seq<u64>,b:Seq<u64>,n:int)
    requires 0 <= n <= a.len(), n <= b.len(), a.take(n) == b.take(n),
    ensures charge(a,n) == charge(b,n),
    decreases n,
{
    if n > 0 {
        assert(a.take(n-1) =~= b.take(n-1));
        assert(a[n-1] == a.take(n)[n-1] == b.take(n)[n-1] == b[n-1]);
        same_prefix(a,b,n-1);
    }
}

#[verifier::prophetic]
pub open spec fn receipts<T, F:Fn(&T)->u64>(rows:Seq<T>, f:F, costs:Seq<u64>) -> bool {
    costs.len() <= rows.len() && forall|i:int| 0 <= i < costs.len() ==>
        call_ensures(f,(&rows[i],),#[trigger] costs[i])
}

/// No extension can fit, regardless of the charges of unobserved rows.
pub proof fn maximal(costs:Seq<u64>, limit:int, budget:int, n:int, j:int)
    requires
        0 <= n < j <= costs.len(), j <= limit, charge(costs,n+1) > budget,
    ensures
        #![verifier::proof_note("A refused next charge excludes every longer priority prefix")]
        charge(costs,j) > budget,
    decreases j - n,
{
    if n + 1 < j {
        maximal(costs,limit,budget,n,j-1);
    }
}

#[verifier::prophetic]
pub open spec fn fitting<T,F:Fn(&T)->u64>(
    rows:Seq<T>, limit:int, budget:int, f:F, n:int,
) -> bool {
    &&& 0 <= n <= rows.len()
    &&& n <= limit
    &&& exists|costs:Seq<u64>| #[trigger] receipts(rows,f,costs) && n <= costs.len()
        && charge(costs,n) <= budget
        && (n == rows.len() || n == limit ||
            (n + 1 == costs.len() && charge(costs,n+1) > budget))
}
}

/// Longest priority prefix within both bounds. Charge in order and stop at
/// the first refusal, without ever summing the entire result in machine words.
#[cfg_attr(verus_keep_ghost, verus_spec(out =>
    requires forall|i:int| 0 <= i < rows@.len() ==> call_requires(measure, (&(#[trigger] rows@[i]),)),
    ensures
        #![verifier::proof_note("A bounded prefix has receipts for every charge and ends only at a bound or the first excess")]
        fitting(rows@,limit as int,budget as int,measure,out as int),
))]
pub fn fitting_prefix<T, F: Fn(&T) -> u64>(
    rows: &[T],
    limit: usize,
    budget: u64,
    measure: F,
) -> usize {
    let mut remaining = budget;
    let mut n = 0;
    #[cfg(verus_keep_ghost)]
    proof_decl! { let ghost mut costs = Seq::<u64>::empty(); }
    #[cfg_attr(verus_keep_ghost, verus_spec(
        invariant
            n <= rows@.len(), n <= limit, n == costs.len(), receipts(rows@,measure,costs),
            charge(costs,n as int) + remaining == budget,
            forall|i:int| 0 <= i < rows@.len() ==> call_requires(measure, (&(#[trigger] rows@[i]),)),
        decreases rows@.len()-n,
    ))]
    while n < rows.len() && n < limit {
        let size = measure(&rows[n]);
        #[cfg(verus_keep_ghost)]
        proof! {
            let next = costs.push(size);
            assert(call_ensures(measure, (&rows@[n as int],), size));
            assert forall|j:int| 0 <= j < next.len() implies
                call_ensures(measure,(&rows@[j],),#[trigger] next[j]) by {
                if j < n { assert(next[j] == costs[j]); }
            }
            assert(receipts(rows@,measure,next));
            assert(next.take(n as int) =~= costs.take(n as int));
            same_prefix(next,costs,n as int);
            assert(charge(next,n+1) == charge(costs,n as int) + size);
            costs = next;
        }
        if size > remaining {
            return n;
        }
        remaining -= size;
        n += 1;
    }
    n
}
