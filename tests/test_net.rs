/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;

fn addr(ip: &str) -> SocketAddr {
    format!("{ip}:2323").parse().unwrap()
}

/// The accepted slot, kept alive by the caller until it is dropped.
fn accepted(admission: Admission) -> Admitted {
    match admission {
        Admission::Accepted(admitted) => admitted,
        Admission::Rejected(Reject::Total(live, max)) => {
            panic!("refused for the total ({live} >= {max})")
        }
        Admission::Rejected(Reject::PerIp(count, max)) => {
            panic!("refused per IP ({count} >= {max})")
        }
    }
}

/// `SYS_child_process_count < BBS_max_client` (`net_server.c:1215`), read against the limit the
/// config holds now: raising `bbs_max_client` opens a slot immediately, which a gate sized at
/// startup would not.
#[tokio::test]
async fn the_total_gate_follows_the_reloaded_limit() {
    let session = crate::session::offline_session();
    let state = session.state.clone();
    state.publish_limits(2, 10);
    let gateway = Gateway::new(state.clone(), std::path::PathBuf::from("/srv/lbbs"));

    let mut held = vec![
        accepted(gateway.admit(addr("10.0.0.1")).await),
        accepted(gateway.admit(addr("10.0.0.2")).await),
    ];
    assert_eq!(gateway.live(), 2);

    let refused = gateway.admit(addr("10.0.0.3")).await;
    assert!(
        matches!(refused, Admission::Rejected(Reject::Total(2, 2))),
        "the third connection is over the limit the config still holds"
    );

    state.publish_limits(3, 10);
    held.push(accepted(gateway.admit(addr("10.0.0.3")).await));
    assert_eq!(gateway.live(), 3);

    // The lower limit takes effect on the next accept, without waiting for the sessions
    // that are already running to leave.
    state.publish_limits(2, 10);
    assert!(matches!(
        gateway.admit(addr("10.0.0.4")).await,
        Admission::Rejected(Reject::Total(3, 2))
    ));

    drop(held);
    assert_eq!(gateway.live(), 0, "a dropped slot is a counted release");
}

/// C tested the total before the per-IP limit, so a connection refused for its address had
/// already taken the parent's slot; the port hands that reservation back rather than leaking
/// one per refused connection.
#[tokio::test]
async fn a_per_ip_rejection_gives_the_total_slot_back() {
    let session = crate::session::offline_session();
    let state = session.state.clone();
    state.publish_limits(5, 1);
    let gateway = Gateway::new(state.clone(), std::path::PathBuf::from("/srv/lbbs"));

    let first = accepted(gateway.admit(addr("10.0.0.1")).await);
    let second = accepted(gateway.admit(addr("10.0.0.2")).await);

    let refused = gateway.admit(addr("10.0.0.1")).await;
    assert!(
        matches!(refused, Admission::Rejected(Reject::PerIp(1, 1))),
        "the second connection from one address is refused for that address"
    );
    assert_eq!(
        gateway.live(),
        2,
        "the refused connection must not keep the slot it reserved"
    );

    drop(first);
    // One address is free again, so its next connection is admitted even though the count
    // for the map entry was cleared with it.
    let again = accepted(gateway.admit(addr("10.0.0.1")).await);
    assert_eq!(again.same_ip, 0);
    assert_eq!(gateway.live(), 2);
    drop(second);
    drop(again);
    assert_eq!(gateway.live(), 0);
}

/// A session is listed under the number its `SID` is spelled from, the way C's child is entered
/// in `hash_dict_pid_sockaddr` (`net_server.c:1226-1236`), and leaves the list on its own when it
/// ends — which is what makes the drain's list the same set of sessions the count covers.
#[tokio::test]
async fn a_session_is_listed_while_it_runs_and_gone_when_it_ends() {
    let session = crate::session::offline_session();
    let state = session.state.clone();
    state.publish_limits(5, 10);
    let gateway = Gateway::new(state.clone(), std::path::PathBuf::from("/srv/lbbs"));

    let admitted = accepted(gateway.admit(addr("10.0.0.1")).await);
    assert_eq!(admitted.sid(), sid_for(admitted.id));

    let id = admitted.id;
    let task = tokio::spawn(async move {
        let _admitted = admitted;
    });
    gateway.track(id, task.abort_handle());
    assert_eq!(gateway.tasks().len(), 1, "listed while it runs");

    task.await.unwrap();
    for _ in 0..20 {
        if gateway.tasks().is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(gateway.tasks().is_empty(), "untracked when the task ends");
    assert_eq!(gateway.live(), 0);
}

/// `net_server.c:988-1001` walks the list and kills one pid at a time, and `1004-1006` reports the
/// walk as `Kill killed of the listed, unlisted counted is not listed`. The three numbers are
/// only honest if a session that was counted but never listed, and one that finished without
/// being reaped, are each counted in their own term.
#[tokio::test]
async fn the_drain_kills_each_listed_session_and_counts_the_rest() {
    let session = crate::session::offline_session();
    let state = session.state.clone();
    state.publish_limits(5, 10);
    let gateway = Gateway::new(state.clone(), std::path::PathBuf::from("/srv/lbbs"));

    let mut running = Vec::new();
    for ip in ["10.0.0.1", "10.0.0.2"] {
        let admitted = accepted(gateway.admit(addr(ip)).await);
        let id = admitted.id;
        let task = tokio::spawn(async move {
            let _admitted = admitted;
            loop {
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        });
        gateway.track(id, task.abort_handle());
        running.push(task);
    }
    // A session the daemon has counted but never spawned a task for: C's parent had the same
    // gap when a child exited before the `hash_dict_set` after its fork.
    let unlisted = accepted(gateway.admit(addr("10.0.0.3")).await);

    // And the mirror image of that gap: a session that ended before its entry was made, so the
    // list holds a task that is already over. C's `kill()` answers that with `ESRCH` and leaves
    // it out of the killed count (`net_server.c:990-995`).
    let ghost = accepted(gateway.admit(addr("10.0.0.4")).await);
    let ghost_id = ghost.id;
    drop(ghost);
    let finished = tokio::spawn(async {});
    let stale = finished.abort_handle();
    finished.await.unwrap();
    gateway.track(ghost_id, stale);

    let (killed, listed, missed) = gateway.kill_listed();
    assert_eq!(
        (killed, listed),
        (2, 2),
        "both listed sessions were running"
    );
    assert_eq!(
        missed, 1,
        "the counted session with no entry is the third number"
    );

    for task in running {
        let err = task
            .await
            .expect_err("a cancelled task joins with an error, not a value");
        assert!(err.is_cancelled(), "{err}");
    }
    // The cancelled tasks gave their slots back on the way out, the unlisted one keeps its.
    assert_eq!(gateway.live(), 1);
    drop(unlisted);
    assert_eq!(gateway.live(), 0);

    let (killed, listed, missed) = gateway.kill_listed();
    assert_eq!(
        (killed, listed, missed),
        (0, 0, 0),
        "with nothing listed there is nothing to kill and nothing to report"
    );
}

/// `net_server.c:952-969` asks for the exit one pid at a time and reports the walk as `Notify %d
/// of the %d child process listed for this pid, %d process counted is not listed`. Unlike the
/// `SIGKILL` wave, this one deletes nothing, so an entry whose session is already over stays in
/// the middle number while the first counts only the ones still running.
#[tokio::test]
async fn the_notify_stage_counts_what_the_first_wave_leaves_behind() {
    let session = crate::session::offline_session();
    let state = session.state.clone();
    state.publish_limits(5, 10);
    let gateway = Gateway::new(state.clone(), std::path::PathBuf::from("/srv/lbbs"));

    let mut running = Vec::new();
    for ip in ["10.0.0.1", "10.0.0.2"] {
        let admitted = accepted(gateway.admit(addr(ip)).await);
        let id = admitted.id;
        let task = tokio::spawn(async move {
            let _admitted = admitted;
            loop {
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        });
        gateway.track(id, task.abort_handle());
        running.push(task);
    }

    let ended = accepted(gateway.admit(addr("10.0.0.3")).await);
    let ended_id = ended.id;
    drop(ended);
    let finished = tokio::spawn(async {});
    let stale = finished.abort_handle();
    finished.await.unwrap();
    gateway.track(ended_id, stale);

    // C's parent forked the child and never reached the `hash_dict_set` after it.
    let stray = accepted(gateway.admit(addr("10.0.0.4")).await);

    assert_eq!(
        gateway.listed_running(),
        (2, 3, 0),
        "the running two were asked, the third is listed but over, and the stray still holds its slot"
    );
    assert_eq!(gateway.live(), 3, "the ended session gave its slot back");

    // The second wave does prune, so once the aborted sessions have released their permits the
    // list is empty and the stray is the whole of the last number.
    let (killed, listed, missed) = gateway.kill_listed();
    assert_eq!(
        (killed, listed, missed),
        (2, 2, 1),
        "the stale entry is pruned before the survivors are counted"
    );
    for task in running {
        assert!(task.await.expect_err("aborted").is_cancelled());
    }
    assert_eq!(gateway.listed_running(), (0, 0, 1));
    drop(stray);
    assert_eq!(gateway.listed_running(), (0, 0, 0));
}
