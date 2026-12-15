//! Finite challenges to the same handoff used by the supervisor. The input
//! alphabet and the journal bound restrict this search, not the Verus theorem.
#![allow(dead_code, reason = "only candidate transitions are driven here")]

#[path = "../../crates/libmcp/src/supervisor/fence.rs"]
mod fence;
#[path = "../../crates/libmcp/src/supervisor/handoff.rs"]
mod handoff;
#[path = "../../crates/libmcp/src/supervisor/restore.rs"]
mod restore;

use handoff::{Cut, Input, Stage, Turn};
use restore::Restore;
use verus_temporal::explore::{Limits, Machine, Observation, explore_exact, replay_exact};

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Key {
    Initialize,
    Catalog,
    Grace,
    Drain,
    Journal(Option<usize>),
    Activate,
    Reject,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Event {
    Idle,
    Expire,
    Fault,
    Live,
    Unconfirmed,
    Same,
    Changed,
    Requested,
    Refresh,
    Freeze,
    Pinned,
    Callback,
    Outstanding,
    Ack,
    Error,
    Stale,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Claim {
    Resolve,
    TimelyPromotion,
    UnconditionalPromotion,
}

struct Candidate {
    length: usize,
    claim: Claim,
}

impl Machine for Candidate {
    type State = Turn;
    type Key = Key;
    type Event = Event;
    type Action = ();

    fn start(&self) -> Turn {
        Turn::Await(Stage::Initialize)
    }

    fn observe(&self, state: Turn) -> Observation<Key, Event, ()> {
        let mut offers = Vec::new();
        let unrestricted = self.claim != Claim::TimelyPromotion;
        let key = match state {
            Turn::Await(Stage::Initialize) => {
                offers.push(Event::Live);
                if self.length == 0 || unrestricted {
                    offers.push(Event::Unconfirmed);
                }
                Key::Initialize
            }
            Turn::Await(Stage::Catalog) => {
                offers.extend([Event::Same, Event::Changed, Event::Requested]);
                Key::Catalog
            }
            Turn::Await(Stage::Grace) => {
                offers.extend([Event::Refresh, Event::Expire]);
                Key::Grace
            }
            Turn::Await(Stage::Drain) => {
                offers.push(Event::Freeze);
                if unrestricted {
                    offers.extend([Event::Pinned, Event::Callback, Event::Outstanding]);
                }
                Key::Drain
            }
            Turn::Await(Stage::Journal(cursor)) => {
                offers.push(Event::Ack);
                if unrestricted {
                    offers.extend([Event::Error, Event::Stale]);
                }
                Key::Journal(cursor.next())
            }
            Turn::Activate => Key::Activate,
            Turn::Reject => Key::Reject,
        };
        let waiting = !matches!(key, Key::Activate | Key::Reject);
        if waiting && unrestricted {
            offers.push(Event::Fault);
            if key != Key::Grace {
                offers.push(Event::Expire);
            }
        }
        let goal = key == Key::Activate || (!waiting && self.claim == Claim::Resolve);
        let mut choices: Vec<_> = offers.into_iter().map(|e| (e, vec![()])).collect();
        if !goal {
            choices.push((Event::Idle, vec![]));
        }
        Observation {
            request: key == Key::Initialize,
            key,
            goal,
            terminal: goal,
            enabled: if waiting { vec![()] } else { vec![] },
            choices,
        }
    }

    fn step(&self, state: Turn, event: &Event) -> Turn {
        let Turn::Await(pending) = state else {
            return state;
        };
        let cut = Cut {
            worker: 1,
            length: self.length,
            pinned: *event == Event::Pinned,
            in_flight: *event == Event::Outstanding,
            callbacks: usize::from(*event == Event::Callback),
        };
        let input = match *event {
            Event::Idle => return Turn::Await(pending),
            Event::Expire => Input::Expire,
            Event::Fault => Input::Fault,
            Event::Live | Event::Unconfirmed => Input::Initialized {
                live: *event == Event::Live,
            },
            Event::Same | Event::Changed | Event::Requested => Input::Listed {
                same: *event == Event::Same,
                refresh: *event == Event::Requested,
            },
            Event::Refresh => Input::Refresh,
            Event::Freeze | Event::Pinned | Event::Callback | Event::Outstanding => {
                Input::Prepared(Restore::begin(cut.worker, cut.length))
            }
            Event::Ack | Event::Error | Event::Stale => Input::Reply {
                from: u64::from(*event != Event::Stale),
                accepted: *event != Event::Error,
            },
        };
        pending.advance(cut, input)
    }
}

const LIMITS: Limits = Limits {
    states: 64,
    edges: 512,
};

fn main() -> Result<(), String> {
    let mut states = 0;
    let mut edges = 0;
    for length in 0..=32 {
        for claim in [Claim::Resolve, Claim::TimelyPromotion] {
            let machine = Candidate { length, claim };
            let report = explore_exact(&machine, &[()], LIMITS);
            if !report.clear() {
                return Err(format!(
                    "{claim:?}, length {length}: frontier {:?}, fault {:?}, deadlock {:?}, unanswered {:?}, cycle {:?}",
                    report.frontier,
                    report.fault,
                    report.deadlock,
                    report.unanswered,
                    report.candidate
                ));
            }
            let path = report
                .reach(|s| s.key == Key::Activate)
                .ok_or_else(|| format!("activation unreachable at length {length}"))?;
            if path.iter().filter(|&&e| e == Event::Ack).count() != length {
                return Err(format!("wrong restore extent at length {length}: {path:?}"));
            }
            states += report.states;
            edges += report.edges;
        }
    }
    println!("handoff: {states} states, {edges} edges; all finite graphs closed");
    for (claim, fair) in [
        (Claim::UnconditionalPromotion, &[()][..]),
        (Claim::Resolve, &[][..]),
    ] {
        let machine = Candidate { length: 1, claim };
        let report = explore_exact(&machine, fair, LIMITS);
        if report.frontier.is_some()
            || report.fault.is_some()
            || report.deadlock.is_some()
            || report.unanswered.is_some()
        {
            return Err(format!("negative control search incomplete for {claim:?}"));
        }
        let Some(run) = &report.candidate else {
            return Err(format!("missing negative control for {claim:?}"));
        };
        replay_exact(&machine, fair, run).map_err(|why| format!("{run:?}: {why:?}"))?;
        println!("{claim:?}, fair={}: replayed {run:?}", !fair.is_empty());
    }
    Ok(())
}
