// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Muting and unmuting in quick succession, against a real server.

#![cfg(feature = "__lk-e2e-test")]

use std::{net::SocketAddr, sync::Arc, time::Duration};

use anyhow::{ensure, Context, Result};
use livekit::{prelude::*, SimulateScenario};
use livekit_api::services::room::{RoomClient, UpdateParticipantOptions};
use livekit_token::{AccessToken, VideoGrants};
use tokio::{
    io::AsyncReadExt,
    net::{TcpListener, TcpStream},
    sync::{mpsc::UnboundedReceiver, watch},
    time::{sleep, timeout},
};

mod common;
use common::{
    audio::{SineParameters, SineTrack},
    test_rooms, TestEnvironment,
};

/// Long enough for every request of a burst to reach the other participant.
const SETTLED: Duration = Duration::from_millis(400);

struct Call {
    sender: Arc<Room>,
    events: UnboundedReceiver<RoomEvent>,
    viewer: Room,
    _viewer_events: UnboundedReceiver<RoomEvent>,
    _sine: SineTrack,
}

impl Call {
    async fn start() -> Result<Self> {
        let mut rooms = test_rooms(2).await?;
        let viewer = rooms.pop().unwrap();
        Self::between(rooms.pop().unwrap(), viewer).await
    }

    async fn between(
        (sender, events): (Room, UnboundedReceiver<RoomEvent>),
        (viewer, _viewer_events): (Room, UnboundedReceiver<RoomEvent>),
    ) -> Result<Self> {
        let sender = Arc::new(sender);
        let params =
            SineParameters { freq: 440.0, amplitude: 0.5, sample_rate: 48_000, num_channels: 1 };
        let mut sine = SineTrack::new(sender.clone(), params);
        sine.publish().await?;
        sleep(SETTLED).await;
        Ok(Self { sender, events, viewer, _viewer_events, _sine: sine })
    }

    fn publication(&self) -> LocalTrackPublication {
        self.sender.local_participant().track_publications().into_values().next().unwrap()
    }

    /// Mutes and unmutes in turn, ending as `muted`.
    async fn toggle(&self, times: usize, muted: bool) {
        for left in (0..times).rev() {
            if muted == (left % 2 == 0) {
                self.publication().mute();
            } else {
                self.publication().unmute();
            }
            tokio::task::yield_now().await;
        }
    }

    fn shown_muted(&self) -> Option<bool> {
        let sender = self.viewer.remote_participants().into_values().next()?;
        Some(sender.track_publications().into_values().next()?.is_muted())
    }

    fn check(&self, muted: bool, case: &str) -> Result<()> {
        let publication = self.publication();
        let enabled = publication.track().unwrap().is_enabled();
        ensure!(publication.is_muted() == muted, "{case}: the sender itself says otherwise");
        ensure!(enabled != muted, "{case}: muted is {muted}, but enabled is {enabled}");
        let shown = self.shown_muted();
        let seen = self.viewer.remote_participants().into_values();
        let seen: Vec<_> = seen.map(|one| (one.sid(), one.track_publications())).collect();
        ensure!(shown == Some(muted), "{case}: muted is {muted}, but others see {seen:?}");
        Ok(())
    }

    async fn reconnect(&mut self, scenario: SimulateScenario, muted: bool) -> Result<()> {
        while self.events.try_recv().is_ok() {}
        let track = self.publication().track().unwrap();
        self.sender.simulate_scenario(scenario).await?;
        let mut is_muted = track.is_muted();
        // All the time until it is back, so that some changes meet the republish.
        let back = async {
            loop {
                is_muted = !is_muted;
                match &track {
                    LocalTrack::Audio(track) if is_muted => track.mute(),
                    LocalTrack::Audio(track) => track.unmute(),
                    LocalTrack::Video(_) => unreachable!(),
                }
                match timeout(Duration::from_millis(3), self.events.recv()).await {
                    Ok(Some(RoomEvent::Reconnected)) => return Ok(()),
                    Ok(None) => anyhow::bail!("the room was closed"),
                    _ => {}
                }
            }
        };
        timeout(Duration::from_secs(30), back).await??;
        self.toggle(3, muted).await;
        Ok(())
    }
}

#[test_log::test(tokio::test(flavor = "multi_thread", worker_threads = 4))]
async fn others_see_the_last_of_quick_mute_changes() -> Result<()> {
    let call = Call::start().await?;
    let mut wrong = Vec::new();
    for pass in 0..40 {
        let muted = pass % 2 == 0;
        call.toggle(7, muted).await;
        sleep(SETTLED).await;
        if let Err(error) = call.check(muted, &format!("burst {pass}")) {
            wrong.push(error.to_string());
        }
    }
    ensure!(wrong.is_empty(), "{} of 40 went wrong: {wrong:#?}", wrong.len());
    Ok(())
}

#[test_log::test(tokio::test(flavor = "multi_thread", worker_threads = 4))]
async fn mute_changes_survive_reconnects() -> Result<()> {
    let mut call = Call::start().await?;
    let mut wrong = Vec::new();
    for pass in 0..12 {
        let muted = pass % 4 < 2;
        let (scenario, kind) = match pass % 2 {
            0 => (SimulateScenario::SignalReconnect, "a signal reconnect"),
            _ => (SimulateScenario::FullReconnect, "a full reconnect"),
        };
        call.reconnect(scenario, muted).await?;
        sleep(SETTLED * 3).await;
        if let Err(error) = call.check(muted, &format!("pass {pass}, {kind}")) {
            wrong.push(error.to_string());
        }
    }
    ensure!(wrong.is_empty(), "{} of 12 went wrong: {wrong:#?}", wrong.len());
    Ok(())
}

/// What a [`start_proxy`] does with what the client sends.
#[derive(Clone, Copy, PartialEq)]
enum Line {
    Open,
    /// The client still believes in the connection, but nothing it writes arrives.
    Swallows,
}

/// A TCP proxy in front of the signalling server. Each new value applies to the connections that
/// are open; [`Line::Open`] after [`Line::Swallows`] cuts them, and new ones work again.
async fn start_proxy(target: String) -> Result<(SocketAddr, watch::Sender<Line>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (line, told) = watch::channel(Line::Open);
    tokio::spawn(async move {
        while let Ok((inbound, _)) = listener.accept().await {
            let (target, mut told) = (target.clone(), told.clone());
            tokio::spawn(async move {
                let outbound = TcpStream::connect(&target).await?;
                let (mut from_client, mut to_client) = inbound.into_split();
                let (mut from_server, mut to_server) = outbound.into_split();
                tokio::select! {
                    _ = tokio::io::copy(&mut from_server, &mut to_client) => return std::io::Result::Ok(()),
                    _ = tokio::io::copy(&mut from_client, &mut to_server) => return Ok(()),
                    _ = told.wait_for(|line| *line == Line::Swallows) => {}
                }
                let mut lost = [0; 4096];
                loop {
                    tokio::select! {
                        read = from_client.read(&mut lost) => if read? == 0 { return Ok(()) },
                        _ = told.wait_for(|line| *line == Line::Open) => return Ok(()),
                    }
                }
            });
        }
    });
    Ok((address, line))
}

/// A connection that is dead already still takes a request, and only the resume shows that it
/// never arrived.
#[test_log::test(tokio::test(flavor = "multi_thread", worker_threads = 4))]
async fn a_mute_change_lost_with_the_connection_is_told_again() -> Result<()> {
    let env = TestEnvironment::from_env_or_defaults();
    let target = env.server_url.split("://").nth(1).context("an address")?.to_owned();
    let (address, line) = start_proxy(target).await?;
    let room = format!("test_room_{}", libwebrtc::native::create_random_uuid());
    let token = |identity: &str| {
        let grants = VideoGrants { room_join: true, room: room.clone(), ..Default::default() };
        let token = AccessToken::with_api_key(&env.api_key, &env.api_secret);
        token.with_grants(grants).with_identity(identity).to_jwt()
    };
    let through = format!("ws://{address}");
    let sender = Room::connect(&through, &token("sender")?, RoomOptions::default()).await?;
    let viewer = Room::connect(&env.server_url, &token("viewer")?, RoomOptions::default()).await?;
    let mut call = Call::between(sender, viewer).await?;
    for muted in [true, false, true] {
        while call.events.try_recv().is_ok() {}
        line.send_replace(Line::Swallows);
        call.toggle(1, muted).await;
        sleep(SETTLED).await;
        ensure!(call.shown_muted() == Some(!muted), "the change was not lost");
        line.send_replace(Line::Open);
        let back = async {
            while let Some(event) = call.events.recv().await {
                ensure!(!matches!(event, RoomEvent::LocalTrackRepublished { .. }), "no resume");
                if matches!(event, RoomEvent::Reconnected) {
                    return Ok(());
                }
            }
            anyhow::bail!("the room was closed")
        };
        timeout(Duration::from_secs(30), back).await??;
        sleep(SETTLED * 2).await;
        call.check(muted, "after the resume")?;
    }
    Ok(())
}

/// The server does so when the permission to publish is lost.
#[test_log::test(tokio::test)]
async fn a_track_the_server_takes_away_is_no_longer_published() -> Result<()> {
    let mut call = Call::start().await?;
    let env = TestEnvironment::from_env_or_defaults();
    let url = env.server_url.replacen("ws", "http", 1);
    let client = RoomClient::with_api_key(&url, &env.api_key, &env.api_secret);
    let me = call.sender.local_participant();
    let sid = call.publication().sid();
    while call.events.try_recv().is_ok() {}
    let permission = livekit_protocol::ParticipantPermission {
        can_subscribe: true,
        can_publish: false,
        ..Default::default()
    };
    let options = UpdateParticipantOptions { permission: Some(permission), ..Default::default() };
    client.update_participant(&call.sender.name(), me.identity().as_str(), options).await?;
    let told = async {
        while let Some(event) = call.events.recv().await {
            if let RoomEvent::LocalTrackUnpublished { publication, .. } = event {
                return Some(publication);
            }
        }
        None
    };
    let gone = timeout(Duration::from_secs(5), told).await.context("nobody tells")?;
    let gone = gone.context("the room was closed")?;
    assert_eq!(gone.sid(), sid);
    assert!(!gone.was_unpublished_for_republish());
    assert!(gone.was_unpublished_by_server());
    assert!(me.track_publications().is_empty());
    Ok(())
}

/// The server may take a track away right after confirming it, before the publish is complete.
#[test_log::test(tokio::test)]
async fn a_track_taken_away_during_its_publish_is_no_longer_published() -> Result<()> {
    let (room, mut events) = test_rooms(1).await?.pop().unwrap();
    let room = Arc::new(room);
    let me = room.local_participant();
    me.withdraw_next_publish();
    let params =
        SineParameters { freq: 440.0, amplitude: 0.5, sample_rate: 48_000, num_channels: 1 };
    let mut sine = SineTrack::new(room.clone(), params);
    sine.publish().await?;
    assert!(me.track_publications().is_empty());
    let told = async {
        while let Some(event) = events.recv().await {
            if let RoomEvent::LocalTrackUnpublished { publication, .. } = event {
                return Some(publication);
            }
        }
        None
    };
    let gone = timeout(Duration::from_secs(5), told).await.context("nobody tells")?;
    assert!(gone.context("the room was closed")?.was_unpublished_by_server());
    Ok(())
}
