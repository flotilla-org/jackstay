# jackstay-net

Carries a Jackstay publication between hosts as an encoded stream over any
byte socket. The sending side consumes a local publication and encodes it; the
receiving side decodes and republishes it as a local Jackstay source. The crate
does not open or authorize the sockets: the host hands them in.

It holds the platform-neutral pieces moved unchanged from Porthole's
`jackstay-bridge`:

- `wire`: the link framing (fixed header, frame descriptor, op list) and the
  JSON control messages (`Hello`, `CodecConfig`, `ClockPing`/`ClockPong`, ...).
- `clock`: the offset and drift estimator that maps producer timestamps onto
  the receiving host's clock.
- `input_relay`: carries Jackstay input connections over the control stream.
- `host_now_ns`: the host monotonic clock the above stamps against.

`wire` and `input_relay` are Unix-only, as the acquisition arena is.

With the `vp9` feature (off by default; it needs libvpx and pkg-config):

- `vp9`: VP9 in software through libvpx, the baseline codec. A small C shim is
  compiled against the installed headers. All encoder settings are in
  `vp9::EncoderConfig`; the defaults are realtime guesses until the codec spike
  ([#139](https://github.com/flotilla-org/jackstay/issues/139)) tunes them.
- `sender`: attaches to any Jackstay CPU publication as a viewer, through its
  Jackstay endpoint (which checks the publication runs as this user) and the
  v3 track handshake, video only. It converts to 4:2:0 or 4:4:4 as
  negotiated, encodes, and sends over the link. The `jackstay-net-send`
  binary runs it:

  ```text
  jackstay-net-send --source <endpoint name> --listen unix:/path/to/link.sock
  ```

- `receiver`: decodes and republishes the stream as a local Jackstay CPU
  source (a `jackstay-producer` source: BGRA, host time) at a Jackstay
  endpoint, started when the first codec configuration arrives and withdrawn
  when the link ends. Timestamps are mapped onto the receiving host's clock
  with the clock pings. The `jackstay-net-recv` binary runs it:

  ```text
  jackstay-net-recv --publish <endpoint name> --connect unix:/path/to/link.sock
  ```

A link is two connections to one address (`unix:<path>` or
`tcp:<host>:<port>`): control first, then media.

The link is not encrypted and does not authenticate its peer. For anything
beyond the local machine, run it inside a tunnel (an SSH-forwarded Unix
socket, Tender, or WireGuard) rather than plain TCP on an open network. The
token (`--token` or `JACKSTAY_NET_TOKEN`) is a shared secret for links that
already run inside such a tunnel: each half sends it in its hello before
checking the peer's, so it guards against a wrong peer on a trusted path, not
against an eavesdropper. Listening on TCP beyond loopback needs a token. A
Unix link socket is bound owner-only.

Input over the link comes in a later step of
[#140](https://github.com/flotilla-org/jackstay/issues/140). Porthole keeps its
macOS bridge (VideoToolbox HEVC, launchd/XPC) on top of this crate.
