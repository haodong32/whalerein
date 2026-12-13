# Transport benchmark fixture

The benchmark measures the real Host → Access → App-Server path inside a
loopback-only container with a shaped `lo` interface. Access serves both the
HTTPS API and the in-process WebSocket transport; there is no external broker.

## Endpoints

| Purpose | Address |
| --- | --- |
| Access HTTPS (reference) | `127.0.0.1:18080` |
| Access WebSocket (`/v1/ws`) | `127.0.0.2:18082` |
| Device HTTPS (client link) | `127.0.0.3:18080` |

The Host attaches to `ws://127.0.0.2:18082/v1/ws` and the pairing invitation
advertises the same endpoint. HTTP recovery traffic from the device uses
`127.0.0.3`, so the client link keeps its own shaping.

## Shaping and sampling

`network.py` shapes traffic to and from `127.0.0.2` (host link) and `127.0.0.3`
(client link) through a netem band on `lo`; `network.probe()` measures TCP round
trips against each public endpoint. `sampler.py` samples established sockets on
the WebSocket port and classifies them by the endpoint address that owns the
connection.

**Known limitation:** Access exposes one WebSocket listener, so the device and
the Host share the host-linked listener. Device WebSocket traffic is therefore
measured on the host link, while device HTTP traffic is measured on the client
link. Device transport latency is not independently shaped. Measuring both
links separately would require one Access instance per link, which changes the
pairing and presence model the benchmark relies on.

## Running

The benchmark requires Docker with `tc`/`ss` support and a loopback-only network
namespace. It cannot run on a developer workstation outside that container; use
the repository `./repo` benchmark target.
