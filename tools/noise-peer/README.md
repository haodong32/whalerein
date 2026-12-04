# noise-peer

This test harness drives the WhaleRein v1 hybrid SIGMA-I handshake and
record layer through `whalerein-crypto`.

```bash
./repo build noise-peer
target/debug/noise-peer --verify-vectors proto/v1/pq_v1_vectors.json
go test ./crypto/identity -run TestPQV1
```

The fixture contains public verification material, encoded handshake messages,
the transcript hash and encrypted application records. Rust reproduces the
fixture and Go independently verifies the transcript, both signatures and both
record directions.

The binary also accepts `initiator` and `responder` for controlled interop
fixtures. The line protocol is documented in [main.rs](src/main.rs).
