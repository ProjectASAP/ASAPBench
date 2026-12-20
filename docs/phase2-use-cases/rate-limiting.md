# Rate Limiting Top Clients

Rate limiting caps the requests of clients that send too many.
A rule reads query results at every check and decides which clients to limit and for how long.
This page lists what public tools query and decide, and the end-to-end cases we benchmark.
Sources: Cloudflare, AWS WAF, Google Cloud Armor, Microsoft Azure Front Door, Fastly.

![Rate limiting](../figures/phase2-use-cases/uc5-rate-limiting.svg)

## 1. Industry examples

| Source | Metrics | Query | Compared against | Decision |
| --- | --- | --- | --- | --- |
| [Cloudflare (2017)](https://blog.cloudflare.com/counting-things-a-lot-of-different-things/) | Requests per client, counted per point of presence | Sliding-window estimate: the previous window's count weighted by the share of it still in the window, plus the current count | Fixed limit | Over the limit, every server in the point of presence mitigates the client until a known end time. On 400 million requests from 270,000 sources: 0.003% of requests wrongly allowed or limited, no false positives. |
| [Cloudflare rate limiting rules](https://developers.cloudflare.com/waf/rate-limiting-rules/parameters/) ([threshold chart](https://developers.cloudflare.com/waf/rate-limiting-rules/find-rate-limit/), [preset](https://blog.cloudflare.com/rate-limiting-delivering-more-rules-and-greater-control/)) | Requests per characteristic: IP, path, header, cookie, country, ASN (autonomous system number), JA3/JA4 (fingerprints of how the client sets up TLS) and others | Count per `period` | Fixed `requests_per_period`; to pick it, a chart shows the top 50 clients over 1 min, 5 min or 1 h | Block (429 by default), challenge or log. `mitigation_timeout` > 0: act on all of the client's requests for that time; 0: act only on requests over the limit. Preset: more than 5 logins in 5 minutes blocks for 15 minutes. |
| [AWS WAF rate-based rule](https://docs.aws.amazon.com/waf/latest/developerguide/waf-rule-statement-type-rate-based-high-level-settings.html) ([caveats](https://docs.aws.amazon.com/waf/latest/developerguide/waf-rule-statement-type-rate-based-caveats.html), [managed keys](https://docs.aws.amazon.com/waf/latest/developerguide/listing-managed-ips.html), [blog](https://aws.amazon.com/blogs/security/three-most-important-aws-waf-rate-based-rules/)) | Requests per source IP by default; also forwarded IP or custom keys | Count over a trailing window of 60, 120, 300 (default) or 600 s, estimated with more weight on recent requests | Fixed limit, at least 10; the AWS blog uses 2,000 per 5 minutes, and 10 for a login page | Rule action (block by default) while the key is over the limit; detection and release usually lag less than 30 s. At most 10,000 IPs per rule; when more exceed the limit, those with the highest rates. |
| [AWS Security Automations for AWS WAF](https://docs.aws.amazon.com/solutions/latest/security-automations-for-aws-waf/step-1.-launch-the-stack.html) ([queries](https://github.com/aws-solutions/aws-waf-security-automations/blob/main/source/log_parser/build_athena_queries.py)) | Requests per IP, optionally also per country or URI | With the Athena log parser: SQL every 5 minutes, `COUNT(*)` per IP per minute (`date_trunc('minute', …)`), `ORDER BY … DESC LIMIT 10000` | Default 100 requests per 5 minutes per IP; 50 bad requests per minute per IP | Add the IP to a blocked set for 240 minutes (`WAF Block Period`) |
| [Google Cloud Armor](https://docs.cloud.google.com/armor/docs/rate-limiting-overview) | Requests per key: IP, header, cookie, path, region, ASN, JA3/JA4 and others, up to 3 combined | Count per `interval_sec`, 10 to 3,600 s | Fixed `rate_limit_threshold_count`; 500 per 60 s in a default security policy; sizing guidance: the 99th percentile of the maximum requests per IP per minute | Throttle: deny requests over the limit for the rest of the interval. Ban: block all of the client's requests for the rest of the interval plus `ban_duration_sec` (60 to 3,600 s), optionally only above a second, higher `ban_threshold_count`. |
| [Cloudflare Pingora `pingora-limits`](https://blog.cloudflare.com/how-pingora-keeps-count/) ([source](https://docs.rs/crate/pingora-limits/latest/source/src/estimator.rs)) | Connections per customer ID, server IP and hostname | Lock-free Count-Min sketch estimate per interval | Fixed connection limit | Reject with 503 over the limit. The estimate never undercounts. |
| [Microsoft Azure Front Door WAF](https://learn.microsoft.com/en-us/azure/web-application-firewall/afds/waf-front-door-rate-limit) | Requests per socket IP by default; in preview, per country or region, ASN or JA4 fingerprint | Count over a fixed window of 1 or 5 minutes, per Front Door server | Fixed `rateLimitThreshold`, e.g. 500 per 5 minutes per JA4 fingerprint; sizing guidance: peak and 99th percentile per key in 5-minute bins over 7 days | Block, JavaScript challenge or log for the rest of the fixed window. Below about 200 requests per minute, some requests over the threshold can get through. |
| [Fastly](https://www.fastly.com/documentation/guides/security/rate-limiting/about-rate-limiting/) | Requests per client IP, shared within a point of presence | Rate counter over a 1, 10 or 60 s window, converted to requests per second; may undercount by up to 10% | Fixed requests per second | Put the client in a penalty box, which logs and blocks its later requests for at least 2 minutes. |

## 2. Query Candidates

| ID | Query | From | ASAPPlanner (b822553) |
| --- | --- | --- | --- |
| Q1 | Top clients: `topk(10, sum by (client_id) (count_over_time(requests[5m])))`, also over `[1m]` | Current workload; Cloudflare threshold chart (top 50); AWS WAF (10,000 highest) | Runs; no sketch without raw data at error target 0.01; with `--ignore-guarantees` the plan uses Count-Min with a heap |
| Q2 | Clients over a limit: `sum by (client_id) (count_over_time(requests[5m])) > 2000` | AWS WAF, Cloudflare, Azure Front Door | Runs; no sketch in the plan, even without raw data |
| Q3 | Count per client over 1 minute: `sum by (client_id) (count_over_time(requests[1m]))`; Fastly also uses `[10s]` and `[1s]` | Google Cloud Armor, AWS Security Automations, Azure Front Door, Fastly | Runs; no sketch in the plan, even without raw data |
| Q4 | Largest per-minute count over the block period: `max_over_time((sum by (client_id) (count_over_time(requests[1m])))[240m:1m])` | AWS Security Automations | Does not run: the planner does not support a subquery above the range |

Checked by running each query through `planeval` on a small synthetic spec, exact and at error target 0.01 without raw data.

The workload (`usecase-study/workloads/uc5_top_clients.json`) runs Q1 over 5 minutes (`top10_clients`) and over 1 minute (`top10_clients_1m`), every minute. Q2, Q3 and Q4 are not in the workload; the rules below apply their limits to the counts of the clients in Q1's top 10.

## 3. Data shape

One stream of requests, one row per request; the value is the client ID, which becomes the `client_id` label.

| Column | Values | Distribution | Source |
| --- | --- | --- | --- |
| time | Timestamp | One request every 2 ms, so 500 per second | Current workload |
| client_id | Integer ID | Normal traffic: Zipf, skew 1.0, over 100,000 clients. <br>Minutes 30 to 70: 3% of requests come from 3 heavy clients (IDs 200000 to 200002), ramping in and out over 20 minutes. <br>Minutes 80 to 110: 2% from 2 heavy clients (IDs 300000 and 300001), ramping over 5 minutes. | Current workload. Many clients: 400 million requests from 270,000 sources ([Cloudflare, 2017](https://blog.cloudflare.com/counting-things-a-lot-of-different-things/)). Real data (`scripts/dataset_tools/real_data.py`): source IP addresses of packets from [CAIDA traces](https://www.caida.org/catalog/datasets/passive_dataset/) of the Equinix Chicago link, 2016-01-21 (`--real`, every 3rd packet, stretched in time to 120 minutes), and of the Equinix NYC link, 2019-01-17 (`--real caida-2019`), and from a [MAWI](https://mawi.wide.ad.jp/mawi/) trace, 2019-01-16 (`--real mawi-2019`); and the client hosts of the [NASA-HTTP](https://ita.ee.lbl.gov/html/contrib/NASA-HTTP.html) log of July 1995, with a 1-second timestamp (`--real nasa`). |

At full share each heavy client sends 1% of requests, between the 8th and 9th largest Zipf clients.

The workload runs 120 minutes and has time and client_id. Path, status code and other keys are not generated.

## 4. Decision rules

A rule has two parts: what it concludes from each query result, and how it aggregates many query results into how long a client is limited. Numbers are the values in each source's own example.

On each query result:

- Cloudflare (2017): a client is over when its sliding-window estimate is above the limit.
- Cloudflare rules: a client is over when its count in `period` is above `requests_per_period`. The preset: more than 5 logins in 5 minutes.
- AWS WAF: a key is over when its count in the window is above the limit, at least 10; the AWS blog uses 2,000 per 5 minutes. At most 10,000 IPs are limited; when more are over, those with the highest rates.
- AWS Security Automations: an IP is over at more than 100 requests per 5 minutes (default), or 50 bad requests per minute.
- Google Cloud Armor: a key is over at more than `rate_limit_threshold_count`, 500 per 60 s in a default security policy. A second, higher `ban_threshold_count` can decide the ban.
- Azure Front Door: a key is over when its count in the fixed 1- or 5-minute window is above `rateLimitThreshold`.
- Fastly: a client is over when its rate is above the configured requests per second. The counter may undercount by up to 10%.
- Cloudflare Pingora: a key is over when its estimated connection count is above the limit. The estimate never undercounts.
- Ours (current): a client is limited when it is in the top 10.

Aggregation over multiple query results:

- Cloudflare (2017): mitigate until a known end time.
- Cloudflare rules: with `mitigation_timeout` > 0, act on all of the client's requests for that time; with 0, act only on requests over the limit. The preset blocks for 15 minutes.
- AWS WAF: limit while the key is over; release usually less than 30 s after it drops below.
- AWS Security Automations: block for 240 minutes.
- Google Cloud Armor: throttle denies requests over the limit for the rest of the interval. Ban blocks all requests for the rest of the interval plus `ban_duration_sec`, 60 to 3,600 s.
- Azure Front Door: limit for the rest of the fixed window.
- Fastly: put the client in the penalty box for at least 2 minutes.
- Cloudflare Pingora: reject with 503 while over the limit.
- Ours (current): cap until the next evaluation, 1 minute later.

The error-bound rules of the other use cases (`--policy bound` and `--policy rerun`) do not apply here: the top-10 answer has no per-client interval to check against a limit, so `run_use_case.py` accepts only `--policy plain` for this use case.

## 5. End-to-end candidates

| ID | Query | On each result | Aggregation | From | Rule in `scripts/use_cases/` |
| --- | --- | --- | --- | --- | --- |
| E1 | Q1, every minute | In the top 10 | Capped until the next evaluation | Current workload | `topk_set.py` |
| E2 | Q1 over 5 minutes, every minute | A client in the top 10 with > 2,000 requests | Limited while over. Applied to the top 10 only, so the 10,000-key cap does not arise | AWS WAF | `aws_waf` in `cases/uc5_rate_limiting.py` |
| E3 | Q2 on login requests | > 5 | Blocked for 15 minutes | Cloudflare (preset) | Not implemented |
| E4 | Q1 over 1 minute (`top10_clients_1m`), every minute | A client in the top 10 with > 500 requests | Banned for 10 evaluations: the rest of the interval plus 600 s (`ban_duration_sec` ours) | Google Cloud Armor | `cloud_armor` |
| E5 | Q2 on a fixed 5-minute window | > `rateLimitThreshold` | Limited for the rest of the window | Azure Front Door | Not implemented |
| E6 | Q1 over 1 minute (`top10_clients_1m`), every minute; Fastly counts over 10 s | A client in the top 10 above 20 requests per second over the minute (rate ours) | Penalty box for 2 minutes | Fastly | `fastly` |
| E7 | Q4, every 5 minutes | > the default 100 requests per 5 minutes | Blocked for 240 minutes | AWS Security Automations | Not implemented; Q4 does not run |

## 6. Benchmark metrics

| Group | Measure | Status |
| --- | --- | --- |
| Query accuracy | Overlap with the exact top 10; relative error of each client's count | Measured |
| Decision | For E1: true positives, false positives and false negatives per client per evaluation; precision and recall; evaluations with identical sets; clients wrongly in the top 10 | Measured |
| Decision | The same for E2, E4 and E6 | Measured |
| Decision | The same for E3, E5 and E7 | Not yet; not implemented |
| Decision | Agreement with the injected heavy clients: heavy clients caught, per rule and arm | Measured |
| Cost | Query latency per evaluation, without plan compile time | Measured |
| Cost | View refresh time and insert throughput; the sketch insertion is replayed in one batch per window, not streamed | Measured |
| Cost | Bytes per evaluation: sketch state bytes plus raw sample bytes read at query (samples × 16 bytes) | Measured |
| Cost | Plan compile time; planning time | Measured |
| Cost | Process peak memory, CPU time and wall time of each `planeval` run | Measured |

Every exact and approximate plan comes from ASAPPlanner and runs in `planeval`.

## 7. Reproduce

```bash
cargo build --release -p aqpbm-cli --features planeval
python3 scripts/use_cases/run_use_case.py 5 --approxbench target/release/approxbench
python3 tools/grafana/generate_dashboards.py
tools/grafana/run.sh
```

`run_use_case.py` runs the exact plan once, then every arm once, and writes rows to `target/grafana-data`. Add `--real`, `--real caida-2019`, `--real mawi-2019` or `--real nasa` for the real data. Dashboard: `http://localhost:3000/d/rate-limiting`.
