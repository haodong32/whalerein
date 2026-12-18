# Transport benchmark fixture

The benchmark measures the real Host → Access → App-Server path inside a
loopback-only container with a shaped `lo` interface. Access serves both the
HTTPS API and the in-process WebSocket transport; there is no external relay.

## Endpoints

| Purpose | Address |
| --- | --- |
| Access HTTPS (reference) | `127.0.0.1:18080` |
| Host WebSocket (`/v1/ws`, host link) | `127.0.0.2:18080` |
| Device HTTPS & WebSocket (client link) | `127.0.0.3:18080` |

Access binds `0.0.0.0:18080` and serves `/v1/ws` on the public HTTP handler.
The Host attaches to `ws://127.0.0.2:18080/v1/ws` (host link), while the
pairing invitation advertises `http://127.0.0.3:18080` and
`ws://127.0.0.3:18080/v1/ws` (client link), so Host and Client links are shaped
independently.

All three addresses are inside the shared `127.0.0.0/8` loopback policy, so
Core accepts the plaintext HTTP origin and WebSocket endpoint the fixture
advertises without widening the policy to non-loopback hosts.

## Shaping and sampling

`network.py` shapes traffic to and from `127.0.0.2` (host link) and `127.0.0.3`
(client link) through a netem band on `lo`; `network.probe()` measures TCP round
trips against each public endpoint. `sampler.py` samples established sockets on
port `18080` and classifies them by the endpoint address that owns the
connection.

## Running

The benchmark requires Docker with `tc`/`ss` support and a loopback-only network
namespace. It cannot run on a developer workstation outside that container; use
the repository `./repo` benchmark target.
