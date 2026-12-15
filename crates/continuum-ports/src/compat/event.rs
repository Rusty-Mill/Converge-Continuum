use super::{
    Checked, caller, conflict, contract, ensure, fails, forbidden, key, ok, outsider, violation,
};
use crate::{
    Event, EventKind, EventPort, ExpectedVersion, MAX_READ, Permission, PortError, RepositoryId,
    Stream, StreamName, Version,
};

fn event(n: u8) -> Checked<Event> {
    let kind =
        EventKind::new("compat.tick").map_err(|e| violation("suite.event", e.to_string()))?;
    Event::new(kind, 1, vec![n]).map_err(|e| violation("suite.event", e.to_string()))
}

fn version(n: u64) -> Checked<Version> {
    Version::new(n).ok_or_else(|| violation("suite.version", "zero".into()))
}

/// The Event port contract, exercised on a fresh stream in `repository`.
pub fn event_port(port: &dyn EventPort, repository: &RepositoryId) -> Checked {
    contract("event.contract", port.contract())?;
    let writer = caller(
        "compat:writer",
        repository,
        &[Permission::AppendEvents, Permission::ReadEvents],
    )?;
    let reader = caller("compat:reader", repository, &[Permission::ReadEvents])?;
    let name = StreamName::new("compat").map_err(|e| violation("suite.stream", e.to_string()))?;
    let stream = Stream {
        repository: repository.clone(),
        name,
    };
    let (e1, e2, e3) = (event(1)?, event(2)?, event(3)?);
    let (v1, v2, v3) = (version(1)?, version(2)?, version(3)?);
    let absent = ExpectedVersion::Absent;

    fails(
        "event.append.forbidden",
        port.append(&reader, &key("e-0")?, &stream, &e1, absent),
        forbidden,
    )?;
    fails(
        "event.read.forbidden",
        port.read(&outsider(repository)?, &stream, None, 1),
        forbidden,
    )?;
    let empty = ok(
        "event.read.empty",
        port.read(&reader, &stream, None, MAX_READ),
    )?;
    ensure(
        "event.read.empty",
        empty.events.is_empty() && empty.head.is_none(),
        || format!("fresh stream read {empty:?}"),
    )?;

    let k1 = key("e-1")?;
    let first = ok(
        "event.append",
        port.append(&writer, &k1, &stream, &e1, absent),
    )?;
    ensure(
        "event.append.first",
        first.position == v1 && !first.replayed,
        || format!("first append {first:?}"),
    )?;
    let replay = ok(
        "event.append.replay",
        port.append(&writer, &k1, &stream, &e1, absent),
    )?;
    ensure(
        "event.append.replay",
        replay.position == v1 && replay.replayed,
        || format!("replay {replay:?}"),
    )?;
    fails(
        "event.append.key-conflict",
        port.append(&writer, &k1, &stream, &e2, absent),
        conflict,
    )?;
    fails(
        "event.append.expected",
        port.append(&writer, &key("e-2")?, &stream, &e2, absent),
        |e| {
            *e == PortError::VersionConflict {
                expected: absent,
                actual: Some(v1),
            }
        },
    )?;
    let second = ok(
        "event.append.next",
        port.append(
            &writer,
            &key("e-3")?,
            &stream,
            &e2,
            ExpectedVersion::Exactly(v1),
        ),
    )?;
    let third = ok(
        "event.append.next",
        port.append(
            &writer,
            &key("e-4")?,
            &stream,
            &e3,
            ExpectedVersion::Exactly(v2),
        ),
    )?;
    ensure(
        "event.append.positions",
        second.position == v2 && third.position == v3,
        || format!("positions {second:?} {third:?}"),
    )?;
    let late = ok(
        "event.append.replay-after-move",
        port.append(&writer, &k1, &stream, &e1, absent),
    )?;
    ensure(
        "event.append.replay-after-move",
        late.position == v1 && late.replayed,
        || format!("late replay {late:?}"),
    )?;

    let page = ok("event.read", port.read(&reader, &stream, None, 2))?;
    let positions: Vec<u64> = page.events.iter().map(|r| r.position.get()).collect();
    ensure(
        "event.read.page",
        positions == [1, 2] && page.head == Some(v3),
        || format!("page {positions:?} head {:?}", page.head),
    )?;
    ensure(
        "event.read.content",
        page.events.first().map(|r| &r.event) == Some(&e1),
        || "replayed content differs".into(),
    )?;
    let rest = ok(
        "event.read.resume",
        port.read(&reader, &stream, Some(v2), MAX_READ),
    )?;
    let resumed: Vec<u64> = rest.events.iter().map(|r| r.position.get()).collect();
    ensure("event.read.resume", resumed == [3], || {
        format!("resume after 2 read {resumed:?}")
    })?;
    let caught_up = ok(
        "event.read.caught-up",
        port.read(&reader, &stream, Some(v3), MAX_READ),
    )?;
    ensure(
        "event.read.caught-up",
        caught_up.events.is_empty() && caught_up.head == Some(v3),
        || format!("{caught_up:?}"),
    )?;

    let invalid = |e: &PortError| matches!(e, PortError::Invalid(_));
    fails(
        "event.read.ahead",
        port.read(&reader, &stream, Some(version(4)?), 1),
        invalid,
    )?;
    fails(
        "event.read.limit-zero",
        port.read(&reader, &stream, None, 0),
        invalid,
    )?;
    fails(
        "event.read.limit-max",
        port.read(&reader, &stream, None, MAX_READ + 1),
        invalid,
    )
}
