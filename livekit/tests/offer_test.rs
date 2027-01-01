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

//! An offer that stays without an answer. A server that refuses one only logs it, so the client has
//! to notice. A connection that stalls is something else.

#![cfg(feature = "__lk-e2e-test")]

use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{ensure, Context, Result};
use futures_util::StreamExt;
use libwebrtc::audio_stream::native::NativeAudioStream;
use livekit::{prelude::*, SimulateScenario};
use livekit_token::{AccessToken, VideoGrants};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{mpsc::UnboundedReceiver, watch},
    time::{sleep, timeout},
};

mod common;
use common::{
    audio::{SineParameters, SineTrack},
    test_rooms, TestEnvironment,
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

/// A TCP proxy in front of the signalling server that can hold back what is sent, for each direction
/// on its own. Nothing is lost. Media goes another way.
struct Line {
    address: SocketAddr,
    holds_client: watch::Sender<bool>,
    holds_server: watch::Sender<bool>,
}

impl Line {
    async fn to(target: String) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (holds_client, client_held) = watch::channel(false);
        let (holds_server, server_held) = watch::channel(false);
        tokio::spawn(async move {
            while let Ok((outer, _)) = listener.accept().await {
                let Ok(inner) = TcpStream::connect(&target).await else { continue };
                let (from_client, to_client) = outer.into_split();
                let (from_server, to_server) = inner.into_split();
                let (client_held, server_held) = (client_held.clone(), server_held.clone());
                tokio::spawn(async move {
                    tokio::select! {
                        _ = pass_on(from_client, to_server, client_held) => {}
                        _ = pass_on(from_server, to_client, server_held) => {}
                    }
                });
            }
        });
        Ok(Self { address, holds_client, holds_server })
    }
}

async fn pass_on(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    mut held: watch::Receiver<bool>,
) -> Result<()> {
    let mut bytes = vec![0; 1 << 16];
    loop {
        let count = from.read(&mut bytes).await?;
        held.wait_for(|held| !held).await?;
        if count == 0 {
            return Ok(());
        }
        to.write_all(&bytes[..count]).await?;
    }
}

/// The longest time without the tone, until `is_over`.
async fn longest_gap(mut sound: NativeAudioStream, mut is_over: watch::Receiver<bool>) -> Duration {
    let (mut longest, mut last) = (Duration::ZERO, Instant::now());
    loop {
        let frame = tokio::select! {
            frame = sound.next() => frame,
            _ = is_over.wait_for(|is_over| *is_over) => return longest.max(last.elapsed()),
        };
        // Once the track is over, only the end is awaited.
        let Some(frame) = frame else {
            let _ = is_over.wait_for(|is_over| *is_over).await;
            return longest.max(last.elapsed());
        };
        if frame.data.iter().any(|sample| sample.unsigned_abs() > 4000) {
            longest = longest.max(last.elapsed());
            last = Instant::now();
        }
    }
}

/// The voice does not take the way of the signals, so a short stall there need not be heard.
#[test_log::test(tokio::test(flavor = "multi_thread", worker_threads = 2))]
async fn silent_signalling_does_not_end_a_working_call() -> Result<()> {
    let env = TestEnvironment::from_env_or_defaults();
    let target = env.server_url.split("://").nth(1).context("an address")?.to_owned();
    let line = Line::to(target).await?;
    let room = format!("test_room_{}", libwebrtc::native::create_random_uuid());
    let token = |identity: &str| {
        let grants = VideoGrants { room_join: true, room: room.clone(), ..Default::default() };
        let token = AccessToken::with_api_key(&env.api_key, &env.api_secret);
        token.with_grants(grants).with_identity(identity).to_jwt()
    };
    let through = format!("ws://{}", line.address);
    let (_listener, mut heard) =
        Room::connect(&through, &token("listener")?, RoomOptions::default()).await?;
    let (speaker, _events) =
        Room::connect(&env.server_url, &token("speaker")?, RoomOptions::default()).await?;
    let speaker = Arc::new(speaker);
    let _first = publish(&speaker).await?;
    let first = wait_for(&mut heard, Duration::from_secs(10), is_sound).await?;
    let RoomEvent::TrackSubscribed { track: RemoteTrack::Audio(track), .. } = first else {
        anyhow::bail!("{first:?}");
    };
    let (end, is_over) = watch::channel(false);
    sleep(Duration::from_secs(1)).await;
    let gap =
        tokio::spawn(longest_gap(NativeAudioStream::new(track.rtc_track(), 48_000, 1), is_over));

    // The listener learns of the second sound, and its offer for it gets stuck.
    line.holds_client.send_replace(true);
    let _second = publish(&speaker).await?;
    wait_for(&mut heard, Duration::from_secs(5), |event| {
        matches!(event, RoomEvent::TrackPublished { .. })
    })
    .await?;
    sleep(Duration::from_millis(500)).await;
    line.holds_server.send_replace(true);
    sleep(Duration::from_secs(12)).await;
    line.holds_client.send_replace(false);
    line.holds_server.send_replace(false);

    let second = wait_for(&mut heard, Duration::from_secs(5), |event| {
        is_sound(event) || matches!(event, RoomEvent::Reconnecting)
    })
    .await?;
    // Whatever the silence has started would have happened by then.
    sleep(Duration::from_secs(5)).await;
    end.send_replace(true);
    let gap = gap.await?;
    ensure!(is_sound(&second), "a new connection, and no voice for {gap:?}");
    ensure!(gap < Duration::from_millis(300), "no voice for {gap:?}");
    Ok(())
}
