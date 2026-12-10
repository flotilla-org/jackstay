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
- `sender`: attaches to any Jackstay CPU publication as a viewer (v3 track
  handshake, video only), converts to 4:2:0 or 4:4:4 as negotiated, encodes,
  and sends over the link. The `jackstay-net-send` binary runs it:

  ```text
  jackstay-net-send --source <publication socket> --listen unix:/path/to/link.sock
  ```

- `receiver`: decodes and republishes the stream as a local Jackstay CPU
  source (v3 track handshake, one video track, BGRA, host time). The source
  socket is bound when the first codec configuration arrives and unlinked when
  the link ends. Timestamps are mapped onto the receiving host's clock with
  the clock pings. The `jackstay-net-recv` binary runs it:

  ```text
  jackstay-net-recv --publish /path/to/republished.sock --connect unix:/path/to/link.sock
  ```

A link is two connections to one address (`unix:<path>` or
`tcp:<host>:<port>`): control first, then media.

The link is not encrypted, and its token is a shared secret, not transport
authentication. For anything beyond the local machine, run it through a
tunnel (an SSH-forwarded Unix socket, or WireGuard) rather than plain TCP on
an open network. Listening on TCP beyond loopback needs a token
(`--token` or `JACKSTAY_NET_TOKEN`).

Input over the link comes in a later step of
[#140](https://github.com/flotilla-org/jackstay/issues/140). Porthole keeps its
macOS bridge (VideoToolbox HEVC, launchd/XPC) on top of this crate.
