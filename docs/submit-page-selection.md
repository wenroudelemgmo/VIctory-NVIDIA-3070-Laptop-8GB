# Submit-time page selection and flight retirement

The submitting thread can see about 10,000 buffer refresh candidates per frame. Many references already hold the bytes that the title will read. Each shadow now checks its own copy stamps against the live write-watch coverage before it enters the update batch. This selection runs serially. Existing workers can still perform the resulting buffer updates.

For published, multi-page references with a covering copy stamp, the journal identifies the first and last pages whose writes are newer than the copy. The update retains the interval between those pages and clips both ends to the original reference. In-flight shader writes or unproven coverage retain the full interval. Selection is repeated at the flush boundary so a remapping or intervening title write can invalidate the earlier coverage.

A flight also records the union of its declared buffer writes and texture readbacks before it enters the submission queue. As older flights retire, the relay rebuilds the outstanding union from those compact ranges. The lazy, narrowed ranges still depend on current shadow state and are evaluated at retirement. The queue limit and fence ordering are unchanged.

## Before and after

Local Windows gameplay logs from builds before the initial implementation and after the relay change are identified below. The timestamps are UTC. Each column covers 30 consecutive reporting windows. Times and candidate counts are medians of per-window measurements, and the slow-frame percentage pools individual frames across those windows.

| Metric | Before, session 27500 | After, session 10076, first comparison | After, session 10076, final windows |
|---|---:|---:|---:|
| UTC interval | Nov 29 22:08:03 to 22:08:34 | Nov 30 12:26:35 to 12:27:06 | Nov 30 12:27:46 to 12:28:17 |
| Preparing, ms/frame | 75.45 | 64.30 | 73.50 |
| Buffer refresh, ms/frame | 24.60 | 22.95 | 24.80 |
| Candidates/frame | 10,224 | 10,173 | 10,557 |
| Flushes/frame | 41 | 41 | 42 |
| Median window p99, ms | 160.8 | 137.4 | 162.5 |
| Frames above 100 ms | 65/347 (18.7%) | 59/402 (14.7%) | 71/361 (19.7%) |
| Longest interval, ms | 226.0 | 226.1 | 302.7 |

The first comparison had lower preparation time and fewer slow frames at a similar candidate count. The final windows of the same run had a worse tail. These are unsynchronised gameplay captures. They show how the result varied during the run and do not establish a repeatable improvement in frame pacing. The captures predate integration with the current upstream main branch.

### Log excerpts

From `victory-nvidia-play-20261129-220506-27500.log`:

```text
2026-11-29T22:08:34.442302Z  INFO victory_gpu::frame_times: frame times: 11 frames, median 82.3 ms, p95 175.0, p99 175.0, longest 175.0; 11 over 50 ms, 3 over 100 ms
```

From `victory-nvidia-play-20261130-122453-10076.log`:

```text
2026-11-30T12:27:06.509444Z  INFO victory_gpu::frame_times: frame times: 10 frames, median 85.4 ms, p95 189.8, p99 189.8, longest 189.8; 10 over 50 ms, 4 over 100 ms
2026-11-30T12:28:17.398208Z  INFO victory_gpu::frame_times: frame times: 13 frames, median 74.6 ms, p95 99.6, p99 129.4, longest 129.4; 13 over 50 ms, 1 over 100 ms
```

## Repeating the comparison

Use the same save, route, graphics settings and warmed shader cache. Record slow-frame counts, window p99, GPU idle time during submit, refresh bytes and refresh time. Start a fresh process with `VICTORY_SUBMIT_DIRTY_PAGES=0` to isolate the effect of serial page selection while keeping the relay change active. The `by page selection` counter counts references discarded in full. A shortened range still counts as a candidate.

A later local experiment parallelised page selection. Black texture flicker was reported during that experiment. This PR uses the earlier serial implementation and its session 10076 measurements. The cause of the visual issue remains unverified.
