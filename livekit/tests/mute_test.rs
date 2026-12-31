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

use std::{sync::Arc, time::Duration};

use anyhow::{ensure, Result};
use livekit::{prelude::*, SimulateScenario};
use tokio::{
    sync::mpsc::UnboundedReceiver,
    time::{sleep, timeout},
};

mod common;
use common::{
    audio::{SineParameters, SineTrack},
    test_rooms,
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
        let (viewer, _viewer_events) = rooms.pop().unwrap();
        let (sender, events) = rooms.pop().unwrap();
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
