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

/// A field change may be necessary for a frame even if a later write
/// hides that field. Every retained frame must be independently loadable.
proof fn conditioned<T>(s:Seq<T>, u:Seq<(usize,T)>, i:int, ready:spec_fn(T)->bool)
    requires
        indices(s.len(),u), 0 <= i < s.len(),
        forall|j:int| 0 <= j < u.len() ==> ready((#[trigger] u[j]).1),
        ready(s[i]) || exists|j:int| 0 <= j < u.len() && (#[trigger] u[j]).0 == i,
    ensures rebase(s,u).len() == s.len(), ready(rebase(s,u)[i]),
    decreases u.len(),
{
    if u.len() > 0 {
        let k = u.len()-1;
        let (r,t) = u[k];
        assert(u.last() == u[k]);
        let a = s.update(r as int,t);
        let v = u.drop_last();
        assert forall|j:int| 0 <= j < v.len() implies
            (#[trigger] v[j]).0 < a.len() && ready(v[j].1) by {
            assert(v[j] == u[j]);
        }
        if !ready(a[i]) {
            let j = choose|j:int| 0 <= j < u.len() && (#[trigger] u[j]).0 == i;
            assert(j < k);
            assert(v[j].0 == i);
        }
        conditioned(a,v,i,ready);
    }
}

pub proof fn loadable<T>(s:Seq<T>, e:Selection<T>, ready:spec_fn(T)->bool)
    requires
        valid(s.len(),e), ready(e.0),
        forall|j:int| 0 <= j < e.2.len() ==> ready((#[trigger] e.2[j]).1),
        forall|i:int| 0 <= i < s.len() && !(e.1 is Some && e.1->Some_0 == i)
            ==> ready(#[trigger] s[i]) || exists|j:int| 0 <= j < e.2.len() && (#[trigger] e.2[j]).0 == i,
    ensures
        #![verifier::proof_note("Every replay frame meets the loader premise, not merely the last writer")]
        forall|i:int| 0 <= i < compact(s,e).len() ==> ready(#[trigger] compact(s,e)[i]),
{
    let t = rebase(s,e.2);
    rebased(s,e.2,|_:T| Option::<bool>::None);
    if let Some(d) = e.1 { t.remove_ensures(d as int); }
    assert forall|i:int| 0 <= i < compact(s,e).len() implies ready(#[trigger] compact(s,e)[i]) by {
        if i < compact(s,e).len()-1 {
            let j = if e.1 is Some && e.1->Some_0 <= i { i+1 } else { i };
            assert(compact(s,e)[i] == t[j]);
            assert(ready(s[j]) || exists|k:int| 0 <= k < e.2.len() && (#[trigger] e.2[k]).0 == j);
            conditioned(s,e.2,j,ready);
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

/// Each choice concerns a single original frame. Costs are measured after
/// normalization; a superseded slot contributes no bytes to the new journal.
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(super) enum Change<T> {
    Keep(usize),
    Retire,
    Rebase(T, usize),
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(super) enum Refusal<E> {
    Full,
    Duplicate,
    Invalid(E),
}

#[cfg(verus_keep_ghost)]
verus! {

pub(super) open spec fn charge<T>(c: Change<T>) -> nat {
    match c {
        Change::Keep(n) | Change::Rebase(_,n) => n as nat,
        Change::Retire => 0,
    }
}

pub(super) open spec fn cost<T>(ds:Seq<Change<T>>) -> nat
    decreases ds.len(),
{
    if ds.len() == 0 { 0 } else { cost(ds.drop_last()) + charge(ds.last()) }
}

pub(super) open spec fn revision<T>(d:Change<T>) -> T
    recommends d is Rebase,
{
    match d { Change::Rebase(t,_) => t, _ => arbitrary() }
}

pub(super) open spec fn staged<T>(ds:Seq<Change<T>>, retired:Option<usize>, u:Seq<(usize,T)>) -> bool {
    &&& retired is Some ==> retired->Some_0 < ds.len()
    &&& forall|i:int| 0 <= i < ds.len() ==>
        ((#[trigger] ds[i] is Retire) == (retired is Some && retired->Some_0 == i))
    &&& forall|j:int| 0 <= j < u.len() ==> {
        let (i,t) = #[trigger] u[j];
        &&& i < ds.len()
        &&& ds[i as int] is Rebase && revision(ds[i as int]) == t
    }
    &&& forall|i:int| 0 <= i < ds.len() && #[trigger] ds[i] is Rebase ==>
        exists|j:int| 0 <= j < u.len() && (#[trigger] u[j]).0 == i
}

#[verifier::prophetic]
pub(super) open spec fn inspected<T,E,F:Fn(&T)->Result<Change<T>,E>>(
    s:Seq<T>, f:F, ds:Seq<Change<T>>,
) -> bool {
    ds.len() <= s.len() && forall|i:int| 0 <= i < ds.len() ==>
        call_ensures(f,(&s[i],),Ok(#[trigger] ds[i]))
}

#[verifier::prophetic]
pub(super) open spec fn accepted<T,E,F:Fn(&T)->Result<Change<T>,E>>(
    s:Seq<T>, t:Seq<T>, current:T, size:nat, budget:nat, limit:nat, f:F,
) -> bool {
    &&& t.len() <= limit
    &&& exists|ds:Seq<Change<T>>, retired:Option<usize>, u:Seq<(usize,T)>|
        #[trigger] staged(ds,retired,u) && inspected(s,f,ds) && ds.len() == s.len()
        && size + cost(ds) <= budget
        && valid(s.len(),(current,retired,u))
        && t == compact(s,(current,retired,u))
}

#[verifier::prophetic]
pub(super) open spec fn refused<T,E,F:Fn(&T)->Result<Change<T>,E>>(
    s:Seq<T>, size:nat, budget:nat, limit:nat, f:F, reason:Refusal<E>,
) -> bool {
    match reason {
        Refusal::Full => s.len() > limit || size > budget ||
            exists|ds:Seq<Change<T>>| #[trigger] inspected(s,f,ds)
                && (size + cost(ds) > budget ||
                    (ds.len() == s.len() >= limit && forall|i:int| 0 <= i < ds.len()
                        ==> !(#[trigger] ds[i] is Retire))),
        Refusal::Duplicate => exists|ds:Seq<Change<T>>| #[trigger] inspected(s,f,ds) &&
            exists|j:int| 0 <= j < ds.len()-1 && #[trigger] ds[j] is Retire && ds.last() is Retire,
        Refusal::Invalid(error) => exists|i:int| 0 <= i < s.len() &&
            call_ensures(f,(&(#[trigger] s[i]),),Err(error)),
    }
}

proof fn stage<T>(
    ds:Seq<Change<T>>, retired:Option<usize>, u:Seq<(usize,T)>, c:Change<T>, n:usize,
)
    requires staged(ds,retired,u), n == ds.len(), c is Retire ==> retired is None,
    ensures staged(ds.push(c), if c is Retire { Some(n) } else { retired },
        if c is Rebase { u.push((n,revision(c))) } else {u}),
{
    let after = ds.push(c);
    let v = if c is Rebase { u.push((n,revision(c))) } else {u};
    assert forall|j:int| 0 <= j < v.len() implies {
        let (i,t) = #[trigger] v[j];
        &&& i < after.len()
        &&& after[i as int] is Rebase && revision(after[i as int]) == t
    } by {
        if j < u.len() {
            assert(v[j] == u[j]);
            assert(u[j].0 < n);
        }
    }
    assert forall|i:int| 0 <= i < after.len() && #[trigger] after[i] is Rebase implies
        exists|j:int| 0 <= j < v.len() && (#[trigger] v[j]).0 == i by {
        if i < n {
            assert(ds[i] is Rebase);
            let j = choose|j:int| 0 <= j < u.len() && (#[trigger] u[j]).0 == i;
            assert(v[j] == u[j]);
        } else {
            assert(v[u.len() as int].0 == i);
        }
    }
}
}

/// The decoder is responsible for slot identity and the serialized length of
/// each decision. No decoder or budget error can publish a partial plan.
#[cfg_attr(verus_keep_ghost, verus_spec(out =>
    requires forall|i:int| 0 <= i < old(entries)@.len() ==>
        call_requires(inspect, (&(#[trigger] old(entries)@[i]),)),
    ensures
        #![verifier::proof_note("Admit exactly the inspected changes within both bounds or leave the journal intact with a witness")]
        match out {
            Ok(()) => accepted(old(entries)@, final(entries)@, current, size as nat,
                budget as nat, limit as nat, inspect),
            Err(e) => final(entries)@ == old(entries)@ &&
                refused(old(entries)@,size as nat,budget as nat,limit as nat,inspect,e),
        },
))]
pub(super) fn admit<T, E, F: Fn(&T) -> Result<Change<T>, E>>(
    entries: &mut Vec<T>,
    current: T,
    size: usize,
    budget: usize,
    limit: usize,
    inspect: F,
) -> Result<(), Refusal<E>> {
    if entries.len() > limit || size > budget {
        return Err(Refusal::Full);
    }
    let mut remaining = budget - size;
    let mut retired = None;
    let mut changes = Vec::new();
    let mut i = 0;
    #[cfg(verus_keep_ghost)]
    proof_decl! { let ghost mut ds = Seq::<Change<T>>::empty(); }
    #[cfg_attr(verus_keep_ghost, verus_spec(
        invariant
            entries@ == old(entries)@,
            i == ds.len() <= entries.len() <= limit,
            size + cost(ds) + remaining == budget,
            staged(ds,retired,changes@), inspected(entries@,inspect,ds),
            forall|j:int| 0 <= j < entries.len() ==> call_requires(inspect,(&(#[trigger] entries@[j]),)),
        decreases entries.len()-i,
    ))]
    while i < entries.len() {
        let decision = match inspect(&entries[i]) {
            Ok(c) => c,
            Err(error) => {
                #[cfg(verus_keep_ghost)]
                proof! { assert(call_ensures(inspect,(&entries@[i as int],),Err(error))); }
                return Err(Refusal::Invalid(error));
            }
        };
        #[cfg(verus_keep_ghost)]
        proof! {
            let next = ds.push(decision);
            assert(call_ensures(inspect,(&entries@[i as int],),Ok(decision)));
            assert forall|j:int| 0 <= j < next.len() implies
                call_ensures(inspect,(&entries@[j],),Ok(#[trigger] next[j])) by {
                if j < i { assert(next[j] == ds[j]); }
            }
            assert(inspected(entries@,inspect,next));
            assert(next.last() == decision && next.drop_last() =~= ds);
            assert(cost(next) == cost(ds) + charge(decision));
            if decision is Retire && retired is Some {
                assert(ds[retired->Some_0 as int] is Retire);
                assert(next[retired->Some_0 as int] is Retire);
                assert(exists|j:int| 0 <= j < next.len()-1 && #[trigger] next[j] is Retire && next.last() is Retire);
            } else {
                stage(ds,retired,changes@,decision,i);
            }
            ds = next;
        }
        let bytes = match decision {
            Change::Retire => {
                if retired.is_some() {
                    return Err(Refusal::Duplicate);
                }
                retired = Some(i);
                0
            }
            Change::Keep(n) => n,
            Change::Rebase(t, n) => {
                changes.push((i, t));
                n
            }
        };
        if bytes > remaining {
            return Err(Refusal::Full);
        }
        remaining -= bytes;
        i += 1;
    }
    if retired.is_none() && entries.len() == limit {
        return Err(Refusal::Full);
    }
    #[cfg(verus_keep_ghost)]
    proof! {
        assert(indices(entries.len() as nat,changes@));
        assert(valid(entries.len() as nat,(current,retired,changes@)));
    }
    publish(entries, current, retired, changes);
    Ok(())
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
