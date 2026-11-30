# Approx-bench: Five Use Cases

## Two stages

**Stage 1: sketch configuration → approx query result.**
Given an error guarantee, ASAPPlanner picks the sketches.
We measure the query result's error and the cost: latency, insert throughput, memory.

**Stage 2: approx query result → application decision.**
The input is stage 1's approx results, over every configuration and trial.
We measure the decision fidelity against the measured result error.

Beyond the assumed rule of each use case below, ASAPBench implements rules from industry for each use case in `scripts/use_cases/cases/*.py`; the pages under [phase2-use-cases](phase2-use-cases/) list them with their sources ([DDoS detection](phase2-use-cases/ddos.md), [resource scaling](phase2-use-cases/resource-scaling.md), [video experience](phase2-use-cases/video-experience.md), [canary release](phase2-use-cases/canary.md), [rate limiting](phase2-use-cases/rate-limiting.md)).
A rule can read an approximate answer as a point, or as the interval its error bound gives, taking no action or rerunning the exact plan when the interval leaves the check open (`run_use_case.py --policy plain|bound|rerun`, `scripts/use_cases/bounds.py`); rate limiting runs the plain policy only.
Each rule's decisions are also scored against the incidents injected into the data (`scripts/use_cases/scenario.py`).

## 1. DDoS detection

A TCP SYN flood is a DDoS attack.
A botnet sends many SYN packets to one server, from many source IPs.
The server runs out of bandwidth or resources.
During the attack, the server sees many more distinct source IPs, and the entropy of the source IPs changes.
So operators watch these two numbers for each server.
They use alerting rules that are evaluated every 5 seconds, as below.
The best window size is unknown, so the rules query several windows, 10 s and 5 s.
A target server may receive millions of packets per second.
So one window holds 100K to over 1M samples.
Source: PromSketch (Zhu et al., PVLDB 18(8), 2025), §2.2. <https://www.vldb.org/pvldb/vol18/p2348-zhu.pdf>

```yaml
rules:
- evaluation_interval: 5s
- type: alert
- expr: entropy_over_time(src_ip{vm="instance1"}[10s]) > entropy_threshold
- expr: distinct_over_time(src_ip{vm="instance1"}[10s]) > volume_threshold
- expr: distinct_over_time(src_ip{vm="instance1"}[5s]) > volume_threshold
```

**Query input data.**
PromSketch evaluates entropy and distinct counting on CAIDA traces of source IP addresses from a NYC Equinix backbone link, captured on 2018-12-20 and 2019-01-17.
It also uses synthetic data: 10M Zipf-distributed samples, 10M uniform samples in [0, 10^5], and a dynamic trace that cycles through Zipf, uniform and normal distributions, 1M samples each.

**Application input data.**
Every 5 seconds, the alerting rule receives the entropy of source IPs over the past 10 seconds, and the number of distinct source IPs over the past 10 and 5 seconds, for instance1.

**Application.**
Each rule has its own alert, which fires while that rule's condition holds.
ASAPBench also has a rule that fires when any of the three conditions holds at 4 evaluations in a row (`promsketch_for_15s`).
The paper uses the alert to find the start and the end of an attack.

### Stage 1

**Error.**
Relative error of the entropy and of each distinct count.

**Result.**
Whether the error stays within the guarantee, and at what cost.

### Stage 2

**Question.**
Does the approx alert fire at exactly the evaluations where the exact alert fires?

**Fidelity metrics.**
- TP / FP / FN / TN per evaluation.
- Onset delay: evaluations from the exact alert's start to the approx alert's start.
- End delay: evaluations from the exact alert's end to the approx alert's end.
- Gaps in the approx alert while the exact alert stays on.

**Example graph.**

```text
evaluation    1 2 3 4 5 6 7 8 9 10 11 12
exact alert   . . █ █ █ █ █ █ .  .  .  .
approx alert  . . . █ █ . █ █ █  .  █  .
                    a   b     c     d

a: onset delay   b: gap   c: end delay   d: FP outside the attack
```

**Result.**
Whether the alert on approx results fires during the attack and only then, how many evaluations late it starts and ends, and up to which measured error.

## 2. Cloud resource scaling

A cloud platform scales resources up and down to save cost, for example the number of pods.
A scheduler decides when to scale.
It decides from statistics of CPU, memory and pod count over a recent window.
For example, every minute, recording rules compute each container's p95 CPU and p95 memory over the past 5 minutes, and the average pod count, as below.
ASAPBench's workload (`uc2_autoscaling.json`) has no pod count metric, so it does not run the third query.
The rules store the results.
The scheduler reads the stored results and decides whether to scale each container.
A standard Google Cloud cluster can have up to 256 pods per node and 100 nodes.
So cluster-level monitoring can query 100K or more series.
Source: PromSketch, §2.2.

```yaml
rules:
- evaluation_interval: 1m
- type: record
- expr: quantile_over_time(0.95, container_memory{dimension="used"}[5m])
- expr: quantile_over_time(0.95, container_cpu{dimension="used"}[5m])
- expr: avg_over_time(pod_number[5m])
```

**Query input data.**
PromSketch evaluates `quantile_over_time` and `avg_over_time` on Google Cluster Data 2019, using `start_time` as the time and `average_usage.memory` as the memory usage. <https://github.com/google/cluster-data>
It also uses the synthetic data of use case 1.

**Application input data.**
Every minute, the scheduler receives each container's p95 CPU and p95 memory over the past 5 minutes.

**Application.**
The scheduler reads the results every minute.
It scales a container up when its p95 CPU rises above 0.8 cores or its p95 memory rises above 1.5 GB (assumed rule).
It scales the container down when its p95 CPU falls below 0.4 cores and its p95 memory below 0.75 GB (assumed rule).
It acts once per crossing.

### Stage 1

**Error.**
Rank error of p95 CPU and p95 memory.

**Result.**
Whether the error stays within the guarantee, and at what cost.

### Stage 2

**Question.**
Does the scheduler take the same scaling actions on each container, at the same evaluations, on approx results as on exact results?

**Fidelity metrics.**
- TP / FP / FN / TN of scaling actions per container per evaluation.
- Onset delay: evaluations from an exact scaling action to the matching approx action.

**Example graph.**
One container:

```text
evaluation     1 2 3 4 5 6 7 8
exact action   . . ↑ . . . ↓ .
approx action  . . . ↑ . ↑ ↓ .
                     a   b

↑: scale up   ↓: scale down
a: onset delay   b: FP
```

**Result.**
Whether the scheduler on approx results takes the scaling actions it takes on exact results, how many evaluations late, and up to which measured error.

## 3. Video experience monitoring

A video provider loses ad and subscription revenue when viewers have a bad experience.
So it watches video quality, for example bitrate and buffering.
Each viewing session sends a summary.
Every minute, analysts compute quality statistics over these summaries.
They compute them for each group of viewers, for example each city, device, ISP or CDN, and their combinations.
For example, the query below computes the entropy of bitrate and the L1 norm of the buffering ratio for each city.
A high L1 norm of the buffering ratio is a common sign of a streaming problem.
Source: Hydra (Manousis et al., PVLDB 15(11), 2022), §2.1. <https://vldb.org/pvldb/vol15/p3249-manousis.pdf>

```sql
SELECT City, Entropy(Bitrate), L1Norm(Buffering)
FROM SessionSummaries
GROUP BY City
```

**Query input data.**
Hydra uses a real trace of video session summaries from one major US-based streaming-video provider.
The trace is about 5 GB and clusters into up to 700K subpopulations.
It also uses synthetic multidimensional data drawn from Zipf distributions with skewness from 0.7 to 0.99.

**Application input data.**
ASAPBench's queries (`uc3_video.json`) do not filter or group by city: each returns one answer per subpopulation, one combination of city, ISP, CDN and device (named city.isp.cdn.device).
Every minute, the anomaly detector receives each subpopulation's entropy of bitrate and L1 norm of buffering.

**Application.**
An anomaly detector reads the result every minute.
It flags a subpopulation when its L1 norm of buffering is more than 3 standard deviations above its mean over the previous 30 minutes (assumed rule).

### Stage 1

**Error.**
Relative error of each subpopulation's entropy and L1 norm.

**Result.**
Whether the error stays within the guarantee, and at what cost.

### Stage 2

**Question.**
Does the detector flag the same subpopulations, at the same evaluations, on approx results as on exact results?

**Fidelity metrics.**
- TP / FP / FN / TN per subpopulation per evaluation.
- Onset delay: evaluations from a subpopulation's exact flag starting to its approx flag starting.
- Gaps in a subpopulation's approx flag while its exact flag stays on.

**Example graph.**

```text
evaluation                     1 2 3 4 5 6 7 8
subpopulation A flag  exact    . . █ █ █ █ █ .
                      approx   . . . █ █ . █ .
                                     a   b
subpopulation B flag  exact    . . . . . . . .
                      approx   . . . . █ . . .
                              c

a: onset delay   b: gap   c: FP
```

**Result.**
Whether the detector on approx results flags the subpopulations with a buffering problem and no others, how many evaluations late, and up to which measured error.

## 4. Canary release analysis

A team releases a new version of a service.
Before the full rollout, a small share of the traffic goes to the new version, called the canary.
The rest of the traffic still goes to the old version, called the stable.
Every minute, an analysis step compares the p99 latency of both versions over the past 5 minutes, as below.
If the canary is clearly slower, the new version is rolled back.
Otherwise, the canary is promoted.
In Flagger's example, the canary starts with 2% of the traffic and gains 2% per minute, up to 50%.
So early in a rollout, the canary's p99 rests on far fewer samples than the stable version's.
Flagger usually reads pre-bucketed histograms (`histogram_quantile`).
We assume raw latency samples, so the quantile is computed exactly or with a sketch.
Source: Flagger documentation, Deployment Strategies. <https://docs.flagger.app/usage/deployment-strategies>

```promql
quantile_over_time(0.99, request_latency{version="canary"}[5m])
  > 1.1 * quantile_over_time(0.99, request_latency{version="stable"}[5m])
```

**Query input data.**
Real: no public data labels latency as canary or stable.
The Alibaba microservices trace 2021 has real response times for each call. <https://github.com/alibaba/clusterdata/tree/master/cluster-trace-microservices-v2021>
We hash each call of one service into a fixed 5% canary share, the rest stable, and raise the canary's latency during the same periods as the synthetic data (`scripts/dataset_tools/real_data.py`).
Synthetic (in ASAPBench): both versions draw latency from the same Pareto distribution, and the canary gets a fixed 5% of the samples.
The canary's latency rises by 8%, which stays under the 10% tolerance, and later by 25%.

**Application input data.**
Every minute, the rollout controller receives the p99 latency of the canary and of the stable version over the past 5 minutes.

**Application.**
A rollout controller reads the result every minute.
It rolls back after the canary is judged slower in 3 consecutive checks (assumed rule).
It promotes the canary after 10 checks with no 3 consecutive slower ones (assumed rule).
ASAPBench also implements the rules of Flagger, Argo Rollouts, AWS CloudWatch and Keptn; they also read the canary's success rate and p95 latency (`success_rate_canary`, `p95_canary`).

### Stage 1

**Error.**
Rank error of each p99.

**Result.**
Whether the error stays within the guarantee, and at what cost.

### Stage 2

**Question.**
Does the controller make the same promote-or-rollback decision, at the same evaluation, on approx results as on exact results?

**Fidelity metrics.**
- TP / FP / FN / TN over rollouts: FP rolls back a good canary, FN promotes a bad one.
- Decision delay: evaluations from the exact rollback (or promotion) to the approx one.
- Gaps in the approx "slower" judgement while the exact one stays on, since each gap resets the 3-check count.

**Example graph.**

```text
evaluation       1 2 3 4 5 6 7 8
exact  slower    . . █ █ █ █ █ █
approx slower    . . █ █ . █ █ █
exact  action    . . . . R . . .
approx action    . . . . . . . R
                         a     b

R: rollback
a: gap, which resets the count   b: decision delay of 3 evaluations
```

**Result.**
Whether the controller on approx results makes the same promote-or-rollback decision, how many evaluations late, and up to which measured error.

## 5. Rate limiting top clients

A few clients can overload an API service by sending too many requests.
So the service limits the clients that send the most requests.
Every minute, it finds the top 10 clients by request count over the past 5 minutes, as below.
Then it caps the requests of these clients.
Cloudflare's rate limiter counts requests per client IP and handles several billion requests a day.
In one sample Cloudflare reports, 400 million requests came from 270,000 distinct client IPs.
Source: Cloudflare blog, "How we built rate limiting capable of scaling to millions of domains", 2017. <https://blog.cloudflare.com/counting-things-a-lot-of-different-things/>

```sql
SELECT client_id, COUNT(*) AS requests
FROM requests
WHERE ts >= now() - INTERVAL '5 minutes'
GROUP BY client_id
ORDER BY requests DESC
LIMIT 10
```

**Query input data.**
Real: source IP addresses of packets from CAIDA traces of 2016 and 2019 and a MAWI trace of 2019, taken as client IDs.
The NASA-HTTP logs from 1995 have 3.46M requests, each with the client host and a 1-second timestamp, and may be freely redistributed. <https://ita.ee.lbl.gov/html/contrib/NASA-HTTP.html>
They average under 1 request per second, so a 5-minute window holds about 200 requests.
Synthetic (in ASAPBench): 100K clients send requests following a Zipf distribution.
Two groups of heavy clients appear in turn, sending 3% and then 2% of all requests.

**Application input data.**
Every minute, the rate limiter receives the 10 clients with the most requests over the past 5 minutes and their request counts.

**Application.**
A rate limiter caps the requests of every client in the top 10 until the next evaluation (assumed rule).

### Stage 1

**Error.**
Overlap with the exact top 10, and relative error of the matched clients' counts.

**Result.**
Whether the error stays within the guarantee, and at what cost.

### Stage 2

**Question.**
Does the rate limiter cap the same clients, at the same evaluations, on approx results as on exact results?

**Fidelity metrics.**
- TP / FP / FN / TN per client per evaluation: FP caps a client outside the exact top 10, FN misses one inside it.
- Onset delay: evaluations from a client entering the exact top 10 to it being capped on approx results.
- Gaps in a client's approx cap while its exact cap stays on.

**Example graph.**

```text
evaluation              1 2 3 4 5 6 7 8
client X capped  exact  . . █ █ █ █ █ █
                 approx . . . █ █ . █ █
                              a   b
client Y capped  exact  . . . . . . . .
                 approx . . . . █ . . .
                                c

a: onset delay   b: gap   c: FP
```

**Result.**
Whether the limiter on approx results caps the heavy clients and no others, how many evaluations after a client turns heavy, and up to which measured error.

---

## Miscellaneous

**Low-level metrics.**
Per evaluation, we can also compare the query results directly: relative error of each value, rank error of quantiles, overlap of top-k sets.
These help explain where a fidelity loss comes from.

**Other applications on the same queries.**
Use case 3 can also feed a dashboard: when exact results show a city's buffering rising over several minutes, do approx results show the rise too?

**Open items.**

- None. Use case 3's synthetic workload is in ASAPBench (`usecase-study/workloads/uc3_video.json`).

<!--
Original notes:
- The query can return the Entropy and L1Norm
- The output: The error can be considered as "approx Entropy is 5% different from exact Entropy".
- Assuming there is a dashboard, if user see a trend of exact result going up, will user see a trend of approx result going up
- Or, if a user see anomaly detected at exact query, will user also see that anomaly is detected (high level)
  - to do that, that means the benchmark will define some metric like what percent of anomaly is also detected (low level)

Query result is the low level thing.
Query result show something is the high level thing.
One benchmark can serve different high level goal differently, if we interpreting the result differently.
-->
