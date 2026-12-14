//! Publish only after all fallible work. Rebases address distinct original
//! entries. Removing the superseded slot last preserves their indices.
#[cfg(verus_keep_ghost)]
use crate::history;
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg(verus_keep_ghost)]
verus! {

pub type Selection<T> = (T, Option<usize>, Seq<(usize, T)>);

pub open spec fn indices<T>(n: nat, u: Seq<(usize, T)>) -> bool {
    forall|j: int| 0 <= j < u.len() ==> (#[trigger] u[j]).0 < n
}

pub open spec fn valid<T>(n: nat, e: Selection<T>) -> bool {
    (e.1 is Some ==> (e.1->Some_0) < n) && indices(n, e.2)
}

pub open spec fn rebase<T>(s: Seq<T>, updates: Seq<(usize, T)>) -> Seq<T>
    decreases updates.len(),
{
    if updates.len() == 0 { s } else {
        let (i, x) = updates.last();
        rebase(s.update(i as int, x), updates.drop_last())
    }
}

pub open spec fn compact<T>(before: Seq<T>, e: Selection<T>) -> Seq<T> {
    let s = rebase(before, e.2);
    match e.1 {
        None => s,
        Some(i) => s.remove(i as int),
    }.push(e.0)
}

/// Project a full frame onto one observable: a slot's configuration,
/// the selected slot, or the common scope. None means no write to that fact.
pub open spec fn latest<T, V>(s: Seq<T>, read: spec_fn(T) -> Option<V>) -> Option<V>
    decreases s.len(),
{
    if s.len() == 0 { None }
    else if read(s.last()) is Some { read(s.last()) }
    else { latest(s.drop_last(), read) }
}

pub open spec fn advance<T, V>(
    x: Option<V>, e: Selection<T>, read: spec_fn(T) -> Option<V>,
) -> Option<V> {
    if read(e.0) is Some { read(e.0) } else { x }
}

/// Adapter obligation for each fact not overwritten by the current frame:
/// the suppressed frame did not write it and rebasing preserves it pointwise.
pub open spec fn preserves<T, V>(
    s: Seq<T>, e: Selection<T>, read: spec_fn(T) -> Option<V>,
) -> bool {
    read(e.0) is None ==> {
        &&& e.1 is Some ==> read(s[(e.1->Some_0) as int]) is None
        &&& forall|j: int| 0 <= j < e.2.len() ==>
            read((#[trigger] e.2[j]).1) == read(s[e.2[j].0 as int])
    }
}

proof fn rebased<T, V>(s: Seq<T>, u: Seq<(usize, T)>, read: spec_fn(T) -> Option<V>)
    requires
        forall|j: int| 0 <= j < u.len() ==>
            (#[trigger] u[j]).0 < s.len() && read(u[j].1) == read(s[u[j].0 as int]),
    ensures
        rebase(s, u).len() == s.len(),
        forall|i: int| 0 <= i < s.len() ==> read(#[trigger] rebase(s, u)[i]) == read(s[i]),
    decreases u.len(),
{
    if u.len() > 0 {
        let (i, x) = u.last();
        let t = s.update(i as int, x);
        assert forall|j: int| 0 <= j < u.drop_last().len() implies
            (#[trigger] u.drop_last()[j]).0 < t.len()
            && read(u.drop_last()[j].1) == read(t[u.drop_last()[j].0 as int]) by {
            assert(u.drop_last()[j] == u[j]);
        }
        rebased(t, u.drop_last(), read);
    }
}

proof fn unchanged<T, V>(s: Seq<T>, t: Seq<T>, read: spec_fn(T) -> Option<V>)
    requires
        s.len() == t.len(),
        forall|i: int| 0 <= i < s.len() ==> read(#[trigger] s[i]) == read(t[i]),
    ensures latest(s, read) == latest(t, read),
    decreases s.len(),
{
    if s.len() > 0 {
        assert(read(s.last()) == read(t.last()));
        unchanged(s.drop_last(), t.drop_last(), read);
    }
}

proof fn omit<T, V>(s: Seq<T>, i: int, read: spec_fn(T) -> Option<V>)
    requires 0 <= i < s.len(), read(s[i]) is None,
    ensures latest(s.remove(i), read) == latest(s, read),
    decreases s.len(),
{
    s.remove_ensures(i);
    if i == s.len() - 1 {
        assert(s.remove(i) =~= s.drop_last());
    } else {
        assert(s.remove(i).last() == s.last());
        assert(s.remove(i).drop_last() =~= s.drop_last().remove(i));
        omit(s.drop_last(), i, read);
    }
}

pub proof fn selection<T, V>(s: Seq<T>, e: Selection<T>, read: spec_fn(T) -> Option<V>)
    requires valid(s.len(), e), preserves(s, e, read),
    ensures
        #![verifier::proof_note("Compaction denotes one successful overwrite for every observer")]
        latest(compact(s, e), read) == advance(latest(s, read), e, read),
{
    let t = rebase(s, e.2);
    let kept = match e.1 { Some(i) => t.remove(i as int), None => t };
    assert(compact(s, e).drop_last() =~= kept);
    if read(e.0) is None {
        rebased(s, e.2, read);
        unchanged(t, s, read);
        if let Some(i) = e.1 {
            omit(t, i as int, read);
        }
    }
}

/// A compacted journal can replace the entire successful prefix. The suffix
/// may use the same slots again and need not fit in a single journal.
pub proof fn restoration<T, V>(
    journals: Seq<Seq<T>>, accepted: Seq<Selection<T>>, future: Seq<Selection<T>>,
    read: spec_fn(T) -> Option<V>,
)
    requires
        history::trace(journals, accepted, |s: Seq<T>, e: Selection<T>, t: Seq<T>|
            valid(s.len(), e) && preserves(s, e, read) && t == compact(s, e)),
        journals[0].len() == 0,
    ensures
        #![verifier::proof_note("Recovery preserves every slot, scope and active selection under continuation")]
        future.fold_left(latest(journals.last(), read),
            |x: Option<V>, e: Selection<T>| advance(x, e, read))
        == (accepted + future).fold_left(None, |x: Option<V>, e: Selection<T>| advance(x, e, read)),
{
    let edge = |s: Seq<T>, e: Selection<T>, t: Seq<T>|
        valid(s.len(), e) && preserves(s, e, read) && t == compact(s, e);
    let view = |s: Seq<T>| latest(s, read);
    let step = |x: Option<V>, e: Selection<T>| advance(x, e, read);
    assert forall|s: Seq<T>, e: Selection<T>, t: Seq<T>| #[trigger] edge(s, e, t)
        implies view(t) == step(view(s), e) by { selection(s, e, read); }
    history::refine(journals, accepted, edge, view, step, accepted.len() as int);
    history::resume(None, accepted, view(journals.last()), future, step);
}

}

#[cfg_attr(verus_keep_ghost, verus_spec(
    requires valid(old(entries)@.len(), (current, obsolete, updates@)),
    ensures
        #![verifier::proof_note("Publication implements compaction on the original frame identities")]
        final(entries)@ == compact(old(entries)@, (current, obsolete, updates@)),
        final(entries)@.len() == old(entries)@.len() + if obsolete is Some { 0int } else { 1int },
))]
pub(super) fn publish<T>(
    entries: &mut Vec<T>,
    current: T,
    obsolete: Option<usize>,
    updates: Vec<(usize, T)>,
) {
    let mut pending = updates;
    #[cfg_attr(verus_keep_ghost, verus_spec(
        invariant
            entries@.len() == old(entries)@.len(),
            indices(entries@.len(), pending@),
            rebase(entries@, pending@) == rebase(old(entries)@, updates@),
        decreases pending.len(),
    ))]
    while !pending.is_empty() {
        #[cfg(verus_keep_ghost)]
        proof_decl! { let ghost before = pending@; }
        if let Some((index, value)) = pending.pop() {
            #[cfg(verus_keep_ghost)]
            proof! {
                assert(before.last() == (index, value));
                assert(before[before.len() - 1].0 < entries@.len());
                assert(pending@ =~= before.drop_last());
                assert forall|i: int| 0 <= i < pending@.len() implies
                    (#[trigger] pending@[i]).0 < entries@.len() by {
                    assert(pending@[i] == before[i]);
                }
            }
            entries[index] = value;
        }
    }
    #[cfg(verus_keep_ghost)]
    proof! { assert(entries@ == rebase(old(entries)@, updates@)); }
    if let Some(index) = obsolete {
        entries.remove(index);
    }
    entries.push(current);
}
