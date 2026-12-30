# Connection recovery and incident diagnostics

HomeCast checks the sending session every two seconds. Recovery is requested
when the session/capture transport is unavailable, the control keepalive has
failed, or packet sending stops for four checks. A health-check gap of eight
seconds or longer also triggers recovery if no packets have advanced. Elapsed
time alone does not tear down a live sender that continued sending packets.

Successful manual connections and automatic reconnects establish a fresh health
baseline after connection setup and optional startup work finish. The baseline
includes the current wall time and the new sender's packet count, resets stall
tracking, and clears the previous session's rate estimate. A slow reconnect
therefore cannot be mistaken for a sleep/resume event on the next health check.

Each initial RTSP control TCP connection has a five-second deadline. This bounds
the TCP establishment step; discovery, pairing and stream setup take additional
time. Existing individual control read/write timeouts remain in place. A timed
out encrypted control connection is discarded rather than blindly repeating a
request on a potentially ambiguous response/cipher stream.

Automatic recovery still targets the original receiver, refreshes discovery,
and retries up to five times with the existing increasing backoff. It does not
switch to an unrelated speaker. A failed attempt remains eligible for retry.

## Reading the logs

Default application logs include these metadata-only events:

- `Health: session lost`: reason, transport/keepalive status, packet progress,
  elapsed time between health checks, stall count, accumulated underruns and
  received control-packet count. Accumulated underruns do not locate a glitch
  in time and may include ordinary source pauses.
- `RTSP TCP connect started/failed`: receiver endpoint, five-second limit,
  elapsed time and the underlying socket error.
- `RTSP keepalive delayed but succeeded`: request duration and time spent
  waiting for the control connection's lock, logged when either reaches 250 ms.
  These slow-success warnings are limited to once every 30 seconds per session.
- `RTSP keepalive failed`: endpoint/method, request duration, lock wait, count
  of successful requests and elapsed time since the last success.
- `RTSP keepalive healthy`: a periodic successful heartbeat, normally every
  90 seconds for HomePod. The first three successful requests are also logged.
- `Auto-reconnect succeeded/failed`: discovery time, connection/setup time,
  complete attempt time and time since the health check detected the outage.

Outage duration in recovery logs starts at detection, after any earlier request
timeout. It does not directly measure the acoustic interruption. Control and
ICMP delays do not establish when audio arrived at the HomePod.

Audio/RTP event traces and paired source/ALAC dumps remain explicit opt-in
diagnostics with bounded durations. Ordinary desktop launches do not enable
those recordings. PTP and buffered TCP experiments remain opt-in and are not
enabled by the recovery fix.

## Validation

Regression checks cover a slow successful reconnect followed by an immediate
health tick, a delayed check with a still-advancing sender, genuine sending
stalls, backwards wall-clock changes, a virtual five-second hanging TCP connect,
preservation of socket errors, and a successful connection to a local receiver.
Existing retry/receiver selection and encrypted partial-response timeout tests
remain included.

The October 27 incident and implementation verification are recorded under
`research/disconnects/`. Live testing uses Stable's 600 ms render lead; it is a
playback check, not a deliberate network fault injection.
