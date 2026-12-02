use std::{env, future::pending, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use async_nats::{Client, ConnectOptions, Event, Subscriber};
use futures_util::StreamExt;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::unix::{OwnedReadHalf, OwnedWriteHalf},
    sync::mpsc,
    time::{Instant, timeout_at},
};

use super::{CLIENT_ID, Request, connect_verified, ui_socket_path};

pub(super) const IO_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) enum Transport {
    Native {
        client: Client,
        input: String,
        output: Subscriber,
        errors: mpsc::Receiver<String>,
    },
    Unix {
        lines: Lines<BufReader<OwnedReadHalf>>,
        writer: OwnedWriteHalf,
    },
}

impl Transport {
    pub(super) async fn open() -> Result<Self> {
        match env::var("MITHSHELL_TARRAGON_TRANSPORT").as_deref() {
            Err(env::VarError::NotPresent) | Ok("nats") => Self::native().await,
            Ok("unix") => {
                let stream = connect_verified(ui_socket_path())
                    .await
                    .map_err(anyhow::Error::msg)?;
                let (reader, writer) = stream.into_split();
                Ok(Self::Unix {
                    lines: BufReader::new(reader).lines(),
                    writer,
                })
            }
            _ => bail!("MITHSHELL_TARRAGON_TRANSPORT must be nats or unix"),
        }
    }

    async fn native() -> Result<Self> {
        let options = match env::var("TARRAGON_NATS_TOKEN") {
            Ok(token) if !token.is_empty() => ConnectOptions::with_token(token),
            Ok(_) | Err(env::VarError::NotPresent) => ConnectOptions::new(),
            Err(env::VarError::NotUnicode(_)) => bail!("TARRAGON_NATS_TOKEN must be valid UTF-8"),
        };
        let port: u16 = match env::var("TARRAGON_NATS_PORT") {
            Err(env::VarError::NotPresent) => 4222,
            value => value?.parse().context("invalid TARRAGON_NATS_PORT")?,
        };
        let address = format!("127.0.0.1:{port}");
        let (sender, errors) = mpsc::channel(1);
        let client = options
            .ignore_discovered_servers()
            .subscription_capacity(256)
            .reconnect_to_server_callback(|_, previous| async move {
                // The listener owns reconnect. Never let the NATS client resubscribe
                // or flush buffered commands on a new connection. This task is
                // cancelled with the session's runtime.
                if !previous.server_id.is_empty() {
                    pending().await
                } else {
                    None
                }
            })
            .event_callback(move |event| {
                if matches!(
                    event,
                    Event::Disconnected
                        | Event::Closed
                        | Event::SlowConsumer(_)
                        | Event::ServerError(_)
                        | Event::ClientError(_)
                ) {
                    let _ = sender.try_send(event.to_string());
                }
                std::future::ready(())
            })
            .connect(address.as_str())
            .await
            .with_context(|| format!("NATS connection to {address} failed"))?;
        let reply = client
            .request("tarragon.ui.open", Default::default())
            .await
            .context("NATS tarragon.ui.open failed")?;
        let base = std::str::from_utf8(&reply.payload)?;
        let valid = base.strip_prefix("tarragon.session.").is_some_and(|id| {
            !id.is_empty() && !id.contains(['.', '*', '>']) && !id.contains(char::is_whitespace)
        });
        ensure!(valid, "invalid TarraGon NATS session subject");
        let output = client.subscribe(format!("{base}.out")).await?;
        client.flush().await?;
        Ok(Self::Native {
            client,
            input: format!("{base}.in"),
            output,
            errors,
        })
    }

    pub(super) async fn receive(&mut self) -> Result<Vec<u8>> {
        match self {
            Self::Native { output, errors, .. } => tokio::select! {
                biased;
                error = errors.recv() => bail!("NATS: {}", error.as_deref().unwrap_or("closed")),
                message = output.next() => {
                    let message = message.context("NATS subscription closed")?;
                    ensure!(message.payload != b"close"[..], "TarraGon closed the NATS session");
                    Ok(message.payload.to_vec())
                }
            },
            Self::Unix { lines, .. } => Ok(lines
                .next_line()
                .await?
                .context("TarraGon closed the Unix socket")?
                .into_bytes()),
        }
    }

    pub(super) async fn send(&mut self, request: Request<'_>) -> Result<()> {
        let mut data = serde_json::to_vec(&request)?;
        match self {
            Self::Native { client, input, .. } => {
                client.publish(input.clone(), data.into()).await?
            }
            Self::Unix { writer, .. } => {
                data.push(b'\n');
                writer.write_all(&data).await?;
            }
        }
        Ok(())
    }

    #[cfg(feature = "gpui-shell")]
    pub(super) async fn send_action(
        &mut self,
        request: Request<'_>,
        permit: &super::ActionPermit,
    ) -> Result<bool> {
        use std::{
            future::{Future, poll_fn},
            pin::Pin,
            task::Poll,
        };
        use tokio::io::AsyncWrite;

        let mut data = serde_json::to_vec(&request)?;
        match self {
            Self::Native { client, input, .. } => {
                // Once accepted by the NATS transport, publication cannot be recalled.
                let mut publish = std::pin::pin!(client.publish(input.clone(), data.into()));
                match poll_fn(|cx| {
                    permit
                        .if_current(|| publish.as_mut().poll(cx).map(Some))
                        .unwrap_or(Poll::Ready(None))
                })
                .await
                {
                    Some(sent) => sent?,
                    None => return Ok(false),
                }
            }
            Self::Unix { writer, .. } => {
                data.push(b'\n');
                let first = poll_fn(|cx| {
                    permit
                        .if_current(|| Pin::new(&mut *writer).poll_write(cx, &data).map(Some))
                        .unwrap_or(Poll::Ready(None))
                })
                .await;
                let Some(first) = first else { return Ok(false) };
                let first = first?;
                ensure!(first > 0, "TarraGon socket accepted no bytes");
                writer.write_all(&data[first..]).await?;
            }
        }
        Ok(true)
    }

    pub(super) async fn keepalive(&mut self) -> Result<()> {
        if let Self::Native { client, input, .. } = self {
            client.publish(input.clone(), Default::default()).await?;
        }
        Ok(())
    }

    pub(super) async fn close(&mut self, deadline: Instant) {
        let _ = timeout_at(deadline, async {
            if let Self::Native { client, input, .. } = self {
                if client.connection_state() != async_nats::connection::State::Connected {
                    return Ok(());
                }
                client.publish(input.clone(), "close".into()).await?;
                client.flush().await?;
                Ok(())
            } else {
                self.send(Request::Detach {
                    client_id: CLIENT_ID,
                })
                .await
            }
        })
        .await;
    }
}
