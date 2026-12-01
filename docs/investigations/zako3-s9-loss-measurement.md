# S9: is the loss physical? (2026-12-01 03:40Z measurement)

The 2026-11-30 S9 window (13:22Z-16:22Z) had 94 of 419 TTS streams abort, and the tap's
`frames_sent` was roughly three times what the engine received. The open question that
blocked a protocol change (decision 2026-12-01 01:20) was **which hop loses the datagrams**.
The path is `tap → zako3-ae-proxy-ingest → ae-proxy → audio-engine`. The user's own
formulation was "랜선 직결인데 손실날 게 있나" — is this even a link problem?

## What was checked

Everything below is read-only, taken from the live cluster at 2026-12-01 03:35Z-03:50Z.

### 1. The tap does not go through the public LoadBalancer

`zako3-ae-proxy-ingest` is a LoadBalancer Service (ClusterIP `10.100.202.169`, external
`198.135.100.42`), but HQ hands taps the **ClusterIP DNS name**:

```
$ kubectl -n zako3 exec deploy/zako3-hq -- printenv | grep ZK_UDP_PROXY_ADDR
ZK_UDP_PROXY_ADDR=zako3-ae-proxy-ingest.zako3.svc.cluster.local:5000
$ kubectl -n zako3 exec <tap pod> -- getent hosts zako3-ae-proxy-ingest.zako3.svc.cluster.local
10.100.202.169  zako3-ae-proxy-ingest.zako3.svc.cluster.local
```

So the HelmRelease sets `aeProxy.publicAddr` to the in-cluster name, and the `198.135.100.42`
hairpin the 11-29 investigation left unmeasured **is not on the audio path**. NACK return
traffic takes the same in-cluster route. The "LB hairpin" hypothesis for S9 is dead; the
first of the four next-actions in `zako-tts-delay-diagnosis-v3` was already true.

### 2. No NIC-level loss on the three nodes that carry the path

Path nodes: tap `dc2-s1` (10.28.0.105) and `vivace` (10.28.0.112), proxy `dc2-s3`
(10.28.0.109), engine-2 `dc2-s2` (10.28.0.106).

```
$ kubectl get --raw "/api/v1/namespaces/monitoring/services/kube-prometheus-stack-prometheus:9090/proxy/api/v1/query?query=sum by (instance,device) (increase(node_network_receive_drop_total[24h])) > 100"
```

24h result, the whole cluster, every non-virtual interface:

| node | instance | device | rx drops / 24h |
|---|---|---|---|
| winter | 10.0.0.11 | enp12s0 | 17,571 |
| summer | 10.0.0.12 | enp0s31f6 | 800 |

`node_network_receive_errs_total` is empty (0 on every interface). **None of the four path
nodes reports a single receive drop or error.** The two nodes that do drop are not on this
path; `winter` hosts engine-0/1, which carried no session in the S9 window.

### 3. The pods' own UDP counters are flat

```
$ kubectl -n zako3 exec zako3-audio-engine-2 -- grep ^Udp: /proc/net/snmp
Udp: InDatagrams 336911 | InErrors 744545 | OutDatagrams 464981 | RcvbufErrors 744545
$ kubectl -n zako3 exec zako3-ae-proxy-...-r2lbk -- grep ^Udp: /proc/net/snmp
Udp: InDatagrams 136768 | InErrors 8 | OutDatagrams 136768 | RcvbufErrors 8
```

Sampled 25 s apart: engine `InDatagrams` +28, `OutDatagrams` +29, and **`InErrors` /
`RcvbufErrors` did not move** (744,545 both times; the same value they had on 2026-11-30).
The proxy did not move at all (no audio in that window). The engine's 744,545 is a frozen
historical number, not an active drop counter — the pod's receive buffer is not overflowing
today, and that number must not be quoted as an S9 loss rate.

Same window: HQ `stream aborted` 0, engine `no frame arrived` 0 (idle, so this says nothing
about the fix; it only confirms the counters are calm).

## What this rules out

- Public-LB hairpin: not on the path (§1).
- ae-proxy dropping: `dropped_total` series still absent, `InErrors` 8 since start.
- Node NIC / link loss on tap, proxy or engine nodes: no drops, no errors (§2).
- Engine socket receive buffer overflow *now*: `RcvbufErrors` flat (§3).

## What is left

The loss has to be above the NIC and below the application: the sender's own burst. The tap
sends a whole track in one burst (`SenderConfig::default()`, unacked window 512 frames) into
a UDP socket with no flow control, and `frames_sent` is incremented when the *socket* accepts
a frame, not when the peer receives it. A burst larger than the send buffer or a qdisc on the
way is invisible to every counter read above — the kernel counts a `send()` on an unconnected
UDP socket as sent whatever the path does next.

Confirming that needs a counter that does not exist yet: per-request datagram counts on both
ends (`ae-proxy` per request id, engine receive entry per request id). That is the
instrumentation item from decision 2026-12-01 01:20, and it is still the gate on changing
retransmission behaviour.

## Reusable commands

```bash
# path nodes and their IPs
kubectl get nodes -o wide --no-headers | awk '{print $1, $2, $6}'

# NIC drops and errors, 24h, cluster-wide
kubectl get --raw "/api/v1/namespaces/monitoring/services/kube-prometheus-stack-prometheus:9090/proxy/api/v1/query?query=sum by (instance,device) (increase(node_network_receive_drop_total[24h])) > 100"

# pod UDP counters (sample twice; the deltas are the only meaningful number)
kubectl -n zako3 exec <pod> -- grep ^Udp: /proc/net/snmp

# where taps are actually told to send
kubectl -n zako3 exec deploy/zako3-hq -- printenv | grep ZK_UDP_PROXY_ADDR
```
