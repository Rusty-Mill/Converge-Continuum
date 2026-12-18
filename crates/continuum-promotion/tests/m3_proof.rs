//! M3 proof (Mill Board #912): each v1.0 recovery case across several agents'
//! changes against a real bare Git remote. `examples/m3_proof.rs` runs the same
//! scenarios and prints the report; see `docs/m3-proof-v1.md`.
mod common;
mod m3;

fn check(case: m3::Case, confirmed: usize, diverged: usize) {
    case.assert_sound();
    assert_eq!(
        (case.confirmed, case.diverged),
        (confirmed, diverged),
        "{}",
        case.name
    );
}

#[test]
fn case_1_crash_before_durable_intent_leaves_no_trace() {
    check(m3::crash_before_intent(), 1, 0);
}

#[test]
fn case_2_crash_after_intent_resumes_one_winner() {
    check(m3::crash_after_intent(), 1, 2);
}

#[test]
fn case_3_lost_response_confirms_without_a_second_update() {
    check(m3::lost_response(), 1, 1);
}

#[test]
fn case_4a_competing_promotions_in_one_instance_have_one_winner() {
    check(m3::competing_in_one_instance(), 1, 2);
}

#[test]
fn case_4b_racing_instances_have_one_winner_per_round() {
    check(m3::competing_instances(), m3::RACE_ROUNDS, m3::RACE_ROUNDS);
}

#[test]
fn case_5_external_change_is_explicit_divergence_and_stays() {
    check(m3::external_change(), 0, 2);
}

#[test]
fn case_6_crash_during_confirmation_settles_and_duplicates_are_refused() {
    let case = m3::crash_during_confirmation();
    assert_eq!(case.rejected, 1, "the duplicate outcome event is refused");
    check(case, 1, 1);
}
