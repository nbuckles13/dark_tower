//! Env-test: the per-meeting MH -> MC heartbeat against the REAL MC (story 4
//! MH-2; ADR-0039 §1, §6; R-7, R-10, R-34).
//!
//! One live meeting. Its holders are resolved from PER-ENTITY evidence — the
//! participant's `JoinResponse.media_handler_set` urls, mapped to pods through
//! the slot ConfigMaps (`mh_address::pods_serving`) — never "all MH pods".
//!
//! - HEARTBEATS REACH MC, per entity: the participant's OWN MediaHandlerSet
//!   keeps the same members for more than MC's heartbeat deadline N plus one
//!   heartbeat interval (MC arms its deadline per interval). MC declares a
//!   handler Dead when it accepts no heartbeat for THIS meeting from it within
//!   N, removes it and pushes the set without it to every participant — the
//!   crash and zombie legs of `40_resilience_handler_loss.rs` are that
//!   positive arm. So an unchanged set after N + interval means every holder's
//!   heartbeats for this meeting were accepted by MC throughout. No heartbeat
//!   counter is read: it is process-wide, and it moves for any meeting.
//! - STILL HELD, per entity, after that window: a wrong-owner `EndMeeting` for
//!   THIS meeting id (`mh_grpc::holding`; cause `MEETING_ENDED`, so the cause
//!   check passes and the ownership check is what answers) is refused exactly
//!   `FAILED_PRECONDITION` by every holder — an unknown meeting would be
//!   acknowledged instead. MC answered OWNED and MH released nothing: that
//!   answer for THIS meeting id is the whole "no release" proof.
//!
//! The zombie leg (a declared-dead handler answered RELEASED) belongs to MC-B2.
//!
//! # Timing
//!
//! N and the heartbeat interval are DERIVED from MC's published
//! `mc_media_handler_heartbeat_deadline_seconds` (N; interval = N/3), never a
//! literal and never a config file. The hold window is the property itself (a
//! deadline that must pass with nothing happening), not a settle delay.
//!
//! Edge-sum (concurrent Σ P×(N+M)): 0

#![cfg(feature = "flows")]

use env_tests::cluster::ClusterConnection;
use env_tests::fixtures::gc_client::GcClient;
use env_tests::fixtures::metrics::{heartbeat_interval_of, mc_heartbeat_deadline};
use env_tests::fixtures::mh_address::{live_mh_addresses_by_pod, pods_serving};
use env_tests::fixtures::mh_grpc::{self, authed, Holding};
use env_tests::fixtures::participant::meeting_of;
use env_tests::fixtures::{AuthClient, PrometheusClient};
use proto_gen::dark_tower::internal::v1::{EndMeetingRequest, ReleaseCause};

async fn cluster() -> ClusterConnection {
    let cluster = ClusterConnection::new()
        .await
        .expect("Failed to connect to cluster - ensure port-forwards are running");
    cluster.check_ac_health().await.expect("AC must be running");
    cluster.check_gc_health().await.expect("GC must be running");
    cluster
}

#[tokio::test]
async fn every_holder_heartbeats_the_real_mc_and_keeps_the_owned_meeting() {
    let cluster = cluster().await;
    let prom = PrometheusClient::new(&cluster.prometheus_base_url);
    // Config echoes (MC's own published deadline), never a literal.
    let n = mc_heartbeat_deadline(&prom).await;
    let interval = heartbeat_interval_of(n);

    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);
    let mut ps = meeting_of(&auth, &gc, "MH Meeting Heartbeat", &["A"]).await;
    let meeting_id = ps[0].gc.meeting_id.to_string();
    let owner_mc = ps[0].gc.mc_assignment.mc_id.clone();
    let holder_pods = pods_serving(ps[0].handler_set(), &live_mh_addresses_by_pod().await);
    assert!(
        !holder_pods.is_empty(),
        "PRECONDITION: the meeting's handler set is empty on a healthy cluster"
    );
    let holders: Vec<mh_grpc::Handler> = mh_grpc::handlers()
        .await
        .into_iter()
        .filter(|h| holder_pods.contains(&h.name))
        .collect();
    assert_eq!(holders.len(), holder_pods.len(), "every holder pod is live");

    // (1) Heartbeats reach MC: the owner's own handler set keeps its members
    // for more than N + one interval. Without accepted heartbeats for THIS
    // meeting MC would have declared the silent holder Dead by then and sent
    // the set without it.
    let hold = n + interval;
    ps[0].hold_handler_set("HEARTBEATS-ACCEPTED", hold).await;
    eprintln!(
        "45: the owner's handler set kept its {} member(s) for {hold:?} (N {n:?} + interval \
         {interval:?})",
        holder_pods.len()
    );

    // (2) Still held after that window: per entity, by the ownership check's
    // answer for THIS meeting id.
    let token = mh_grpc::mc_service_token(&cluster.ac_base_url).await;
    for h in &holders {
        assert_eq!(
            mh_grpc::holding(&token, h, &meeting_id, &owner_mc).await,
            Holding::Held,
            "HELD on {}: FAILED_PRECONDITION means the meeting is still registered (an unknown \
             meeting is acknowledged); a released meeting would answer OK",
            h.name
        );
    }

    // Positive arm: the REAL owner's EndMeeting is what ends it (MC's own
    // teardown on leave sends the same; here it is driven directly).
    for h in &holders {
        let mut client = mh_grpc::connect(h).await;
        let ack = client
            .end_meeting(authed(
                &token,
                EndMeetingRequest {
                    meeting_id: meeting_id.clone(),
                    mc_id: owner_mc.clone(),
                    cause: ReleaseCause::MeetingEnded as i32,
                },
            ))
            .await
            .expect("the registered owner's EndMeeting is acknowledged")
            .into_inner();
        assert!(ack.acknowledged, "OWNER-END on {}", h.name);
    }
    drop(ps);
}
