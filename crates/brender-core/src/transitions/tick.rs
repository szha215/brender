use crate::{
    models::{Decision, TickTurn, UtcTime, add, after, done, repeated, write},
    settings::Settings,
};
#[must_use]
pub fn has_turn(turn: &TickTurn, id: &str, now: UtcTime) -> bool {
    turn.tick_id.as_deref() == Some(id) && turn.expires_at.is_some_and(|end| now < end)
}
pub fn decide_begin_tick(
    mut turn: TickTurn,
    id: &str,
    settings: &Settings,
    now: UtcTime,
) -> Decision<TickTurn> {
    if turn.tick_id.as_deref() == Some(id) {
        return repeated(turn);
    }
    if turn.expires_at.is_none_or(|end| end <= now) {
        return write(TickTurn {
            tick_id: Some(id.into()),
            expires_at: Some(check!(after(now, settings.tick_turn_seconds))),
            ..TickTurn::default()
        });
    }
    if turn.run_again {
        return done(turn, vec![]);
    }
    turn.run_again = true;
    write(turn)
}
pub fn decide_end_tick(
    mut turn: TickTurn,
    id: &str,
    round: u64,
    may_run_again: bool,
    settings: &Settings,
    now: UtcTime,
) -> Decision<TickTurn> {
    if turn.tick_id.as_deref() != Some(id) || turn.round != round {
        return repeated(turn);
    }
    if turn.run_again && may_run_again {
        turn.expires_at = Some(check!(after(now, settings.tick_turn_seconds)));
        turn.round = check!(add(round, 1));
        turn.run_again = false;
        write(turn)
    } else {
        write(TickTurn::default())
    }
}
