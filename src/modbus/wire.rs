use std::{io, net::SocketAddr, pin::Pin, time::Duration};

use rmodbus::client::ModbusRequest;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket, lookup_host},
    time::timeout,
};

use super::{Endpoint, Protocol};

const MAX_WORDS: u16 = 125;
const MAX_RESPONSE: usize = 9 + 2 * MAX_WORDS as usize;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Error {
    Transport,
    Timeout,
    Frame,
    Exception(u8),
}

impl From<io::Error> for Error {
    fn from(_: io::Error) -> Self {
        Self::Transport
    }
}

type Lookup = Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send>>;

pub(super) struct Client {
    // Dropping a Tokio lookup does not stop the OS resolver. Keep at most
    // one per endpoint across exchange timeouts instead of queuing more.
    lookup: Option<Lookup>,
    endpoint: Endpoint,
    peer: Option<Peer>,
    transaction: u16,
}

impl Client {
    pub(super) fn new(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            lookup: None,
            peer: None,
            transaction: 0,
        }
    }

    pub(super) async fn read(
        &mut self,
        unit: u8,
        register: u16,
        count: u16,
    ) -> Result<Vec<u8>, Error> {
        // Take ownership before awaiting: cancellation must also discard a partial exchange.
        let peer = self.peer.take();
        self.transaction = self.transaction.wrapping_add(1);
        let (request, bytes) = encode(self.transaction, unit, register, count)?;
        timeout(Duration::from_secs(3), async {
            let mut peer = match peer {
                Some(peer) => peer,
                None => {
                    let lookup = self.lookup.get_or_insert_with(|| {
                        let address = (self.endpoint.host.clone(), self.endpoint.port);
                        Box::pin(async move { Ok(lookup_host(address).await?.collect()) })
                    });
                    let addresses = lookup.await;
                    self.lookup = None;
                    Peer::connect(self.endpoint.protocol, &addresses?).await?
                }
            };
            let result = peer.exchange(&request, &bytes).await;
            if matches!(result, Ok(_) | Err(Error::Exception(_))) {
                self.peer = Some(peer);
            }
            result
        })
        .await
        .map_err(|_| Error::Timeout)?
    }
}

enum Peer {
    Tcp(TcpStream),
    Udp(UdpSocket),
}

impl Peer {
    async fn connect(protocol: Protocol, addresses: &[SocketAddr]) -> Result<Self, Error> {
        match protocol {
            Protocol::Tcp => Ok(Self::Tcp(TcpStream::connect(addresses).await?)),
            Protocol::Udp => {
                for remote in addresses {
                    let local = if remote.is_ipv4() {
                        "0.0.0.0:0"
                    } else {
                        "[::]:0"
                    };
                    if let Ok(socket) = UdpSocket::bind(local).await
                        && socket.connect(remote).await.is_ok()
                    {
                        return Ok(Self::Udp(socket));
                    }
                }
                Err(Error::Transport)
            }
        }
    }

    async fn exchange(&mut self, request: &ModbusRequest, bytes: &[u8]) -> Result<Vec<u8>, Error> {
        // One spare byte makes truncation of oversized UDP datagrams detectable.
        let mut frame = [0; MAX_RESPONSE + 1];
        let size = match self {
            Self::Tcp(stream) => {
                stream.write_all(bytes).await?;
                stream.read_exact(&mut frame[..6]).await?;
                let size = response_size(request, &frame[..6])?;
                stream.read_exact(&mut frame[6..size]).await?;
                size
            }
            Self::Udp(socket) => {
                if socket.send(bytes).await? != bytes.len() {
                    return Err(Error::Transport);
                }
                loop {
                    let size = socket.recv(&mut frame).await?;
                    if size < 2 || frame[..2] == request.tr_id.to_be_bytes() {
                        break size;
                    }
                }
            }
        };
        decode(request, &frame[..size])
    }
}

fn encode(
    transaction: u16,
    unit: u8,
    register: u16,
    count: u16,
) -> Result<(ModbusRequest, Vec<u8>), Error> {
    if !(1..=MAX_WORDS).contains(&count) || register.checked_add(count - 1).is_none() {
        return Err(Error::Frame);
    }
    let mut request = ModbusRequest::new_tcp_udp(unit, transaction);
    let mut bytes = Vec::with_capacity(12);
    request
        .generate_get_inputs(register, count, &mut bytes)
        .map_err(|_| Error::Frame)?;
    Ok((request, bytes))
}

// The MBAP length includes the unit. Only the exact success or exception size is possible.
fn response_size(request: &ModbusRequest, frame: &[u8]) -> Result<usize, Error> {
    let [hi, lo, 0, 0, len_hi, len_lo, ..] = frame else {
        return Err(Error::Frame);
    };
    let length = usize::from(u16::from_be_bytes([*len_hi, *len_lo]));
    if u16::from_be_bytes([*hi, *lo]) != request.tr_id
        || (length != 3 && length != 3 + 2 * usize::from(request.count))
    {
        return Err(Error::Frame);
    }
    Ok(6 + length)
}

fn decode(request: &ModbusRequest, frame: &[u8]) -> Result<Vec<u8>, Error> {
    if response_size(request, frame)? != frame.len() || frame[6] != request.unit_id {
        return Err(Error::Frame);
    }
    // rmodbus accepts other function mismatches as exceptions and doesn't enforce count.
    match &frame[7..] {
        [0x84, code] => Err(Error::Exception(*code)),
        [0x04, count, data @ ..]
            if usize::from(*count) == data.len()
                && data.len() == 2 * usize::from(request.count) =>
        {
            Ok(request
                .parse_slice(frame)
                .map_err(|_| Error::Frame)?
                .to_vec())
        }
        _ => Err(Error::Frame),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn stalled_lookup_is_reused_and_cleared_on_completion() {
        for protocol in [Protocol::Tcp, Protocol::Udp] {
            let mut client = Client::new(Endpoint {
                protocol,
                host: "127.0.0.1".into(),
                port: 502,
            });
            let (done, wait) = tokio::sync::oneshot::channel();
            client.lookup = Some(Box::pin(async move { wait.await.unwrap() }));
            for _ in 0..3 {
                assert_eq!(client.read(1, 0, 1).await, Err(Error::Timeout));
                assert!(!done.is_closed());
            }
            done.send(Err(io::Error::other("synthetic lookup failed")))
                .unwrap();
            assert_eq!(client.read(1, 0, 1).await, Err(Error::Transport));
            assert!(client.lookup.is_none());
        }
    }

    #[test]
    fn fc04_and_register_span() {
        let (_, bytes) = encode(0x1234, 0, 65534, 2).unwrap();
        assert_eq!(bytes, [0x12, 0x34, 0, 0, 0, 6, 0, 4, 255, 254, 0, 2]);
        assert!(encode(1, 0, 65535, 1).is_ok());
        for (start, count) in [(0, 0), (0, 126), (0, 65535), (65535, 2), (65412, 125)] {
            assert!(matches!(encode(1, 0, start, count), Err(Error::Frame)));
        }
        let (request, _) = encode(1, 255, 65411, 125).unwrap();
        let mut frame = vec![0, 1, 0, 0, 0, 253, 255, 4, 250];
        frame.extend(0..250);
        assert_eq!(decode(&request, &frame).unwrap(), &frame[9..]);
        frame.push(0);
        assert_eq!(decode(&request, &frame), Err(Error::Frame));
    }

    #[test]
    fn exact_lengths_and_correlation() {
        let (request, _) = encode(1, 7, 0, 2).unwrap();
        let success = [0, 1, 0, 0, 0, 7, 7, 4, 4, 0xff, 0xfe, 0, 1];
        let exception = [0, 1, 0, 0, 0, 3, 7, 0x84, 2];
        assert_eq!(decode(&request, &success), Ok(vec![0xff, 0xfe, 0, 1]));
        assert_eq!(decode(&request, &exception), Err(Error::Exception(2)));
        for frame in [success.as_slice(), exception.as_slice()] {
            for size in 0..frame.len() {
                assert_eq!(decode(&request, &frame[..size]), Err(Error::Frame));
            }
            for field in 0..8 {
                let mut bad = frame.to_vec();
                bad[field] ^= 1;
                assert_eq!(decode(&request, &bad), Err(Error::Frame));
            }
        }
        for bad in [
            &[0, 1, 0, 0, 0, 5, 7, 4, 2, 0, 1][..],
            &[0, 1, 0, 0, 0, 7, 7, 4, 2, 0, 1, 0, 2],
            &[0, 1, 0, 0, 0, 7, 7, 0x84, 2, 0, 1, 0, 2],
            &[0, 1, 0, 0, 0, 3, 7, 4, 0],
        ] {
            assert_eq!(decode(&request, bad), Err(Error::Frame));
        }
    }
}
