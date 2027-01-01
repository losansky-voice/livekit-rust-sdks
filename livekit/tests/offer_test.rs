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

//! An offer that the server refuses. It only logs that, so the client has to notice.

#![cfg(feature = "__lk-e2e-test")]

use std::{sync::Arc, time::Duration};

use anyhow::{ensure, Context, Result};
use livekit::{prelude::*, SimulateScenario};
use tokio::{sync::mpsc::UnboundedReceiver, time::timeout};

mod common;
use common::{
    audio::{SineParameters, SineTrack},
    test_rooms,
};

async fn publish(room: &Arc<Room>) -> Result<SineTrack> {
    let params =
        SineParameters { freq: 440.0, amplitude: 0.5, sample_rate: 48_000, num_channels: 1 };
    let mut sine = SineTrack::new(room.clone(), params);
    sine.publish().await?;
    Ok(sine)
}

async fn wait_for(
    events: &mut UnboundedReceiver<RoomEvent>,
    patience: Duration,
    is_wanted: impl Fn(&RoomEvent) -> bool,
) -> Result<RoomEvent> {
    let wanted = async {
        loop {
            let event = events.recv().await.context("the room is gone")?;
            if is_wanted(&event) {
                return Ok(event);
            }
        }
    };
    timeout(patience, wanted).await.context("nothing happened")?
}

fn is_sound(event: &RoomEvent) -> bool {
    matches!(event, RoomEvent::TrackSubscribed { .. })
}

/// Whoever listens hears the others after a new connection.
#[test_log::test(tokio::test)]
async fn a_refused_offer_leads_to_a_new_connection() -> Result<()> {
    let mut rooms = test_rooms(2).await?;
    let (listener, mut heard) = rooms.pop().unwrap();
    let (speaker, _events) = rooms.pop().unwrap();
    let speaker = Arc::new(speaker);
    listener.overfill_next_offers(1);
    let _first = publish(&speaker).await?;
    // The offer for the second sound waits for the answer to the first.
    let _second = publish(&speaker).await?;
    wait_for(&mut heard, Duration::from_secs(20), |event| matches!(event, RoomEvent::Reconnecting))
        .await?;
    for _ in 0..2 {
        wait_for(&mut heard, Duration::from_secs(20), is_sound).await?;
    }
    Ok(())
}

/// The offer of the resume takes the place of the refused one.
#[test_log::test(tokio::test)]
async fn a_resume_makes_up_for_a_refused_offer() -> Result<()> {
    let mut rooms = test_rooms(2).await?;
    let (listener, mut heard) = rooms.pop().unwrap();
    let (speaker, _events) = rooms.pop().unwrap();
    let speaker = Arc::new(speaker);
    let sid = listener.local_participant().sid();
    listener.overfill_next_offers(1);
    let _first = publish(&speaker).await?;
    let _second = publish(&speaker).await?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    listener.simulate_scenario(SimulateScenario::SignalReconnect).await?;
    for _ in 0..2 {
        wait_for(&mut heard, Duration::from_secs(5), is_sound).await?;
    }
    // By now the refused offer has been without an answer for long enough.
    tokio::time::sleep(Duration::from_secs(10)).await;
    ensure!(listener.local_participant().sid() == sid, "a new connection all the same");
    Ok(())
}

/// The room ends with a reason, so that the application can do something else.
#[test_log::test(tokio::test)]
async fn a_server_that_refuses_every_offer_is_given_up() -> Result<()> {
    let mut rooms = test_rooms(2).await?;
    let (listener, mut told) = rooms.pop().unwrap();
    let (speaker, _events) = rooms.pop().unwrap();
    listener.overfill_next_offers(u32::MAX);
    let _sine = publish(&Arc::new(speaker)).await?;
    let end = wait_for(&mut told, Duration::from_secs(90), |event| {
        matches!(event, RoomEvent::Disconnected { .. })
    })
    .await?;
    let RoomEvent::Disconnected { reason } = end else { unreachable!() };
    ensure!(reason == livekit_protocol::DisconnectReason::MediaFailure, "{reason:?}");
    Ok(())
}
