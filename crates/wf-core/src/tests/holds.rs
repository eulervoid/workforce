use crate::event::{Event, EventBody, HoldPlaced};
use crate::graph::{HeldBy, Readiness};
use crate::hold::HoldScope;
use crate::id::EventId;
use crate::identity::Actor;
use crate::state::{Disposition, State, Trust};
use crate::testing::*;
use crate::validate::Invalid;

fn receive(state: &mut State, event: Event) -> Result<Disposition, Invalid> {
    state
        .receive(event, Trust::Untrusted)
        .map(|received| received.disposition)
}

/// The member `@grace`'s next event, as seen by `state`. Not applied.
fn by_member(fixture: &Fixture, state: &State, now_ms: u64, body: EventBody) -> Event {
    state
        .builder(
            fixture.member_device.key(),
            Actor::Principal(fixture.member.key()),
            now_ms,
        )
        .unwrap()
        .sign(&fixture.member_device, body)
        .unwrap()
}

fn standing(state: &State) -> Vec<EventId> {
    state.holds().iter().map(|hold| hold.id).collect()
}

#[test]
fn any_member_places_and_lifts_a_workforce_hold_and_work_goes_on_once_the_last_is_lifted() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let by_founder = fixture.apply(
        &mut state,
        0,
        2_000,
        EventBody::HoldPlaced(HoldPlaced {
            scope: HoldScope::Workforce,
            note: Some("the release is cut".into()),
        }),
    );
    let by_grace = fixture.apply_as_member(&mut state, 2_001, place_hold(HoldScope::Workforce));
    assert_eq!(standing(&state), [by_founder.id(), by_grace.id()]);
    let hold = state.hold(by_founder.id()).unwrap();
    assert_eq!(hold.by, fixture.founder.key());
    assert_eq!(hold.note.as_deref(), Some("the release is cut"));
    assert!(state.workforce_held());

    // Each lifts the other's.
    fixture.apply_as_member(&mut state, 2_002, lift_hold(&by_founder));
    assert_eq!(standing(&state), [by_grace.id()]);
    assert!(state.workforce_held());
    fixture.apply(&mut state, 0, 2_003, lift_hold(&by_grace));
    assert!(state.holds().is_empty());
    assert!(!state.workforce_held());
}

#[test]
fn only_the_principal_of_a_device_places_or_lifts_a_hold_on_it() {
    let fixture = Fixture::new(2);
    let mut state = fixture.state();
    let founders_device = fixture.devices[1].key();
    let on_device = place_hold(HoldScope::Device(founders_device));

    let refused = by_member(&fixture, &state, 2_000, on_device.clone());
    assert_eq!(
        receive(&mut state, refused),
        Err(Invalid::HoldOnAnotherPrincipalsDevice(founders_device))
    );

    // From another device of the same principal.
    let held = fixture.apply(&mut state, 0, 2_001, on_device);
    assert!(state.held_on(founders_device));
    assert!(!state.held_on(fixture.devices[0].key()));
    assert!(!state.held_on(fixture.member_device.key()));
    assert!(!state.workforce_held());

    let refused = by_member(&fixture, &state, 2_002, lift_hold(&held));
    assert_eq!(
        receive(&mut state, refused),
        Err(Invalid::HoldOnAnotherPrincipalsDevice(founders_device))
    );
    fixture.apply(&mut state, 1, 2_003, lift_hold(&held));
    assert!(!state.held_on(founders_device));
}

#[test]
fn a_hold_on_an_unbound_device_is_refused() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let stranger = crate::identity::DeviceSigner::from_bytes(&[77; 32])
        .unwrap()
        .key();
    let event = fixture.author(&state, 0, 2_000, place_hold(HoldScope::Device(stranger)));
    assert_eq!(
        receive(&mut state, event),
        Err(Invalid::UnknownDevice(stranger))
    );
}

#[test]
fn a_lift_names_a_hold_in_its_causal_past() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let item = fixture.apply(&mut state, 0, 2_000, create("task", "not a hold"));
    let event = fixture.author(&state, 0, 2_001, lift_hold(&item));
    assert_eq!(
        receive(&mut state, event),
        Err(Invalid::UnknownHold(item.id()))
    );
}

#[test]
fn concurrent_lifts_of_one_hold_are_both_admitted_in_either_order() {
    let fixture = Fixture::new(2);
    let mut base = fixture.state();
    let hold = fixture.apply(&mut base, 0, 2_000, place_hold(HoldScope::Workforce));
    let first = fixture.author(&base, 0, 2_001, lift_hold(&hold));
    let second = fixture.author(&base, 1, 2_001, lift_hold(&hold));
    for order in [[&first, &second], [&second, &first]] {
        let mut state = base.clone();
        for event in order {
            assert_eq!(receive(&mut state, event.clone()), Ok(Disposition::Applied));
        }
        assert!(state.holds().is_empty());
    }
}

#[test]
fn open_items_read_held_while_a_workforce_hold_stands_and_a_device_hold_is_no_readiness() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let readiness = |state: &State, item: &Event| {
        let item = state.item_including_archived(item.id().into()).unwrap();
        state.readiness(&state.dependency_graph(), item)
    };
    let task = fixture.apply(&mut state, 0, 2_000, create("task", "work"));
    let gone = fixture.apply(&mut state, 0, 2_001, create("task", "dropped"));
    let stranded = fixture.apply(&mut state, 0, 2_002, create("task", "after dropped"));
    fixture.apply(
        &mut state,
        0,
        2_003,
        depends_on(stranded.id().into(), gone.id().into()),
    );
    fixture.apply(
        &mut state,
        0,
        2_004,
        moved(gone.id().into(), ItemState::Cancelled),
    );
    let device = fixture.devices[0].key();
    let on_device = fixture.apply(&mut state, 0, 2_005, place_hold(HoldScope::Device(device)));
    assert_eq!(readiness(&state, &task), Some(Readiness::Ready));

    let on_workforce = fixture.apply(&mut state, 0, 2_006, place_hold(HoldScope::Workforce));
    assert_eq!(
        readiness(&state, &task),
        Some(Readiness::Held(HeldBy::Workforce))
    );
    assert!(state.ready_items().is_empty());
    assert_eq!(readiness(&state, &stranded), Some(Readiness::Stranded));
    assert_eq!(
        readiness(&state, &gone),
        None,
        "only open items have a readiness"
    );

    fixture.apply(&mut state, 0, 2_007, lift_hold(&on_workforce));
    fixture.apply(&mut state, 0, 2_008, lift_hold(&on_device));
    assert_eq!(readiness(&state, &task), Some(Readiness::Ready));
}
