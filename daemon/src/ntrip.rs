//! A NTRIP handler task for the GPS daemon.
//!
//! This connects to an NTRIP caster and forwards corrections to the GPS device,
//! updating the mounts based on the current GPS location.
//!

use geoutils::Location;
use rtcm_rs::Message;
use tokio::{
    select,
    sync::{mpsc::UnboundedSender, oneshot::Sender as OneshotSender},
    task::JoinHandle,
    time::{self, Duration},
};

use ntrip_client::{MountInfo, NtripClient, NtripHandle};
use tracing::{debug, info, trace, warn};

use crate::{config::Ntrip, error::Error};

pub struct NtripContext {
    config: Ntrip,
    /// The underlying NTRIP client
    client: NtripClient,
    /// A handle to the currently mounted NTRIP service
    mount: Option<CurrentMount>,
    /// The current position of the GPS device
    location: Option<Location>,
    /// A sink for forwarding received RTCM messages to the GPS task for writing to the GPS device
    ntrip_sink: UnboundedSender<(Message, Vec<u8>)>,
}

pub struct NtripActor {
    cmd_tx: UnboundedSender<(NtripCmd, OneshotSender<NtripRes>)>,
    _handle: JoinHandle<Result<(), Error>>,
}

struct CurrentMount {
    info: MountInfo,
    handle: NtripHandle<()>,
}

#[derive(Clone, PartialEq, Debug)]
pub enum NtripState {
    /// NTRIP not configured
    Unconfigured,
    /// NTRIP configured but not mounted
    Available,
    /// NTRIP mounted and running
    Running(MountInfo),
}

/// Commands that can be sent to the NTRIP actor
#[derive(Clone, Debug, PartialEq)]
enum NtripCmd {
    /// Fetch the current NTRIP state
    GetState,

    /// Fetch available mount points
    ListMounts,

    /// A new GPS location update, used to update the NTRIP mountpoint
    UpdateLocation(Location),
}

/// Responses from the NTRIP actor
#[derive(Debug)]
enum NtripRes {
    Ok,

    State(NtripState),

    Mounts(Vec<MountInfo>),

    Error(Error),
}

impl NtripActor {
    /// Spawn a new NTRIP actor with the given configuration
    pub async fn spawn(
        config: Ntrip,
        ntrip_tx: UnboundedSender<(Message, Vec<u8>)>,
    ) -> Result<Self, Error> {
        let ctx = NtripContext::new(config, ntrip_tx).await?;
        Ok(Self::start(ctx, Duration::from_secs(5)))
    }

    fn start(mut ctx: NtripContext, check_period: Duration) -> Self {
        let (cmd_tx, mut cmd_rx) =
            tokio::sync::mpsc::unbounded_channel::<(NtripCmd, OneshotSender<NtripRes>)>();

        let _handle = tokio::task::spawn(async move {
            let mut check = time::interval(check_period);
            let mut delay = check_period;
            loop {
                select! {
                    cmd = cmd_rx.recv() => {
                        let Some((msg, tx)) = cmd else {
                            debug!("NTRIP command channel closed, exiting NTRIP actor");
                            return Ok(());
                        };
                        let _ = tx.send(ctx.handle_cmd(msg).await);
                    },
                    // Stationary receivers may never send another location update.
                    _ = check.tick(), if ctx.mount.is_some() => {
                        delay = match ctx.check_mount().await {
                            Ok(()) => check_period,
                            Err(e) => {
                                warn!("NTRIP remount failed: {e}");
                                (delay * 2).min(Duration::from_secs(60))
                            }
                        };
                        // Don't catch up missed ticks after a slow caster response.
                        check.reset_after(delay);
                    },
                }
            }
        });

        Self { cmd_tx, _handle }
    }

    /// Send a command to the NTRIP actor and await the response
    async fn cmd<R: TryFrom<NtripRes>>(&self, cmd: NtripCmd) -> Result<R, Error> {
        let (tx, rx) = tokio::sync::oneshot::channel();

        trace!("Sending NTRIP command: {:?}", cmd);

        self.cmd_tx
            .send((cmd, tx))
            .map_err(|_| Error::ChannelClosed)?;

        let res = rx.await.map_err(|_| Error::ChannelClosed)?;

        trace!("Received NTRIP response: {:?}", res);

        let res = R::try_from(res).map_err(|_| Error::UnexpectedResponse)?;

        Ok(res)
    }

    /// Fetch the current NTRIP state
    pub async fn get_state(&self) -> Result<NtripState, Error> {
        self.cmd(NtripCmd::GetState).await
    }

    /// List available NTRIP mounts from the caster
    pub async fn list_mounts(&self) -> Result<Vec<MountInfo>, Error> {
        self.cmd(NtripCmd::ListMounts).await
    }

    /// Update the current GPS location, which may trigger a remount if we move far enough from the current NTRIP mount location
    pub async fn update_location(&self, location: Location) -> Result<Option<MountInfo>, Error> {
        self.cmd(NtripCmd::UpdateLocation(location)).await
    }
}

impl NtripContext {
    pub async fn new(
        config: Ntrip,
        ntrip_sink: UnboundedSender<(Message, Vec<u8>)>,
    ) -> Result<Self, Error> {
        let ntrip_client =
            NtripClient::new(config.host.clone(), config.ntrip_creds.clone()).await?;

        Ok(Self {
            config,
            client: ntrip_client,
            mount: None,
            location: None,
            ntrip_sink,
        })
    }

    fn running_mount(&self) -> Option<&CurrentMount> {
        self.mount.as_ref().filter(|m| m.handle.is_running())
    }

    async fn check_mount(&mut self) -> Result<(), Error> {
        if self.running_mount().is_some() {
            return Ok(());
        }

        // Keep the stopped handle until a replacement succeeds so subsequent
        // checks retry even if the caster is temporarily unavailable.
        if let Some(location) = self.location {
            warn!("NTRIP stream stopped, trying to remount");
            time::timeout(Duration::from_secs(15), self.update_location(location))
                .await
                .map_err(|_| anyhow::anyhow!("NTRIP remount timed out"))??;
        }
        Ok(())
    }

    async fn update_location(&mut self, location: Location) -> Result<Option<MountInfo>, Error> {
        trace!(
            "Update location to ({}, {})",
            location.latitude(),
            location.longitude()
        );

        // Update the current location
        self.location = Some(location);

        // If we have a mount, check if it's within the distance threshold.
        // Otherwise, we'll try find a new one.
        match self.running_mount() {
            Some(m) => {
                let distance = m
                    .info
                    .location
                    .distance_to(&location)
                    .map_err(Error::DistanceCalc)?;

                if distance.meters() < self.config.distance_threshold {
                    debug!(
                        "Current mount {} is within distance threshold, no remount needed",
                        m.info.name
                    );
                    return Ok(None);
                }

                info!(
                    "Current mount {} is too far from new location, remounting...",
                    m.info.name
                );
            }
            None => {
                info!("Attempting to find and mount an NTRIP service for new location...");
            }
        }

        // See if we can find a (new|closer) mount
        let server_info = self.client.list_mounts().await.map_err(Error::Ntrip)?;

        let nearest = match server_info.find_nearest(&location) {
            Some((m, d)) if d < self.config.distance_threshold => {
                debug!("Found a closer mount {} at distance {} m", m.name, d);
                m
            }
            _ => {
                warn!("No closer mount found within distance threshold, remounting failed");
                // TODO: if we're out of the distance threshold of the current mount
                // should we drop it or continue using it even though it's far away?
                return Err(Error::NoMountFound);
            }
        };

        // If we found a closer mount, connect to it
        debug!(
            "Connecting to new mount {} at location ({}, {})",
            nearest.name,
            nearest.location.latitude(),
            nearest.location.longitude()
        );
        let handle = self
            .client
            .mount_with_sink(nearest.name.clone(), self.ntrip_sink.clone())
            .await
            .map_err(Error::Ntrip)?;

        info!("Successful (re)mount {}", nearest.name);

        // Update the current mount handle
        self.mount = Some(CurrentMount {
            info: nearest.clone(),
            handle,
        });

        // Return the new mount info
        Ok(Some(nearest.clone()))
    }

    async fn handle_cmd(&mut self, msg: NtripCmd) -> NtripRes {
        match msg {
            NtripCmd::GetState => {
                let state = match self.running_mount() {
                    Some(m) => NtripState::Running(m.info.clone()),
                    None => NtripState::Available,
                };

                NtripRes::State(state)
            }
            NtripCmd::ListMounts => match self.client.list_mounts().await {
                Ok(server_info) => NtripRes::Mounts(server_info.services),
                Err(e) => NtripRes::Error(e.into()),
            },
            NtripCmd::UpdateLocation(location) => match self.update_location(location).await {
                Ok(Some(mount)) => NtripRes::Mounts(vec![mount]),
                Ok(None) => NtripRes::Ok,
                Err(e) => NtripRes::Error(e),
            },
        }
    }
}

impl TryFrom<NtripRes> for Vec<MountInfo> {
    type Error = Error;

    fn try_from(value: NtripRes) -> Result<Self, Self::Error> {
        match value {
            NtripRes::Mounts(m) => Ok(m),
            NtripRes::Error(e) => Err(e),
            _ => Err(Error::UnexpectedResponse),
        }
    }
}

impl TryFrom<NtripRes> for Option<MountInfo> {
    type Error = Error;

    fn try_from(value: NtripRes) -> Result<Self, Self::Error> {
        match value {
            NtripRes::Ok => Ok(None),
            NtripRes::Mounts(m) => Ok(m.into_iter().next()),
            NtripRes::Error(e) => Err(e),
            _ => Err(Error::UnexpectedResponse),
        }
    }
}

impl TryFrom<NtripRes> for NtripState {
    type Error = Error;

    fn try_from(value: NtripRes) -> Result<Self, Self::Error> {
        match value {
            NtripRes::State(s) => Ok(s),
            NtripRes::Error(e) => Err(e),
            _ => Err(Error::UnexpectedResponse),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ntrip_client::{NtripConfig, NtripCredentials};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpStream},
        sync::mpsc::unbounded_channel,
        time::{Duration, timeout},
    };

    // One sourcetable request followed by one mount request. Keep the
    // returned socket open until the test wants the correction stream to end.
    async fn mount(caster: &TcpListener, status: &str) -> TcpStream {
        let table = "STR;TEST;Test;RTCM 3;1005;2;GPS;SNIP;AUS;-37.5;145.0;0;0;test;none;N;N;0;\r\nENDSOURCETABLE\r\n";
        for path in ["/", "/TEST"] {
            let (socket, _) = caster.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.starts_with(&format!("GET {path} HTTP/")));
            while line != "\r\n" {
                line.clear();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            }
            let mut socket = reader.into_inner();
            if path == "/TEST" {
                let response = format!("HTTP/1.0 {status}\r\n\r\n");
                socket.write_all(response.as_bytes()).await.unwrap();
                return socket;
            }
            let response = format!(
                "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{table}",
                table.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
        unreachable!()
    }

    #[tokio::test]
    async fn reconnects_without_movement_after_eof_and_a_failed_retry() {
        timeout(Duration::from_secs(10), async {
            let caster = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let config = Ntrip {
                host: NtripConfig {
                    host: "127.0.0.1".into(),
                    port: caster.local_addr().unwrap().port(),
                    use_tls: false,
                },
                ntrip_creds: NtripCredentials::default(),
                distance_threshold: 10_000.0,
            };
            let (tx, mut rx) = unbounded_channel();
            let ctx = NtripContext::new(config, tx).await.unwrap();
            let actor = NtripActor::start(ctx, Duration::from_millis(100));
            let location = Location::new(-37.51, 145.0);
            let (result, first) =
                tokio::join!(actor.update_location(location), mount(&caster, "200 OK"));
            let running = NtripState::Running(result.unwrap().unwrap());
            assert_eq!(actor.get_state().await.unwrap(), running);
            assert_eq!(actor.update_location(location).await.unwrap(), None);

            drop(first);
            // No further location updates. The caster refuses the first retry.
            drop(mount(&caster, "503 Unavailable").await);
            assert_eq!(actor.get_state().await.unwrap(), NtripState::Available);

            let mut second = mount(&caster, "200 OK").await;
            assert_eq!(actor.get_state().await.unwrap(), running);
            // RTCM 1005, station 1, zero coordinates and a valid CRC24Q.
            let frame = [
                0xd3, 0, 19, 0x3e, 0xd0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x36,
                0xfa, 0xb9,
            ];
            second.write_all(&frame).await.unwrap();
            assert_eq!(rx.recv().await.unwrap().1, frame);

            drop(actor.cmd_tx);
            actor._handle.await.unwrap().unwrap();
        })
        .await
        .expect("timed out waiting for the NTRIP actor");
    }
}
