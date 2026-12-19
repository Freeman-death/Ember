# Historical storage variance

Harness 32b671e, retained at deb7d03. Each row includes all ten post-warmup samples. Times in milliseconds. Peak CV includes throughput and per-run latency medians and p99s. Every workload must pass the 10% threshold for a run to qualify. These are earlier measurements only.

Run | Case | Count | Min | Mean | Median | SD | p95 | p99 | Max | Elapsed CV | Peak CV | Result
---|---|---|---|---|---|---|---|---|---|---|---|---
m1-linux-disk-1|events_enqueue_claim_complete|10|6024.055|6118.940|6079.682|102.961|6351.885|6351.885|6351.885|1.68%|5.80%|Pass
m1-linux-disk-1|events_claim_with_0_done|10|547.351|584.385|570.679|50.196|718.221|718.221|718.221|8.59%|40.38%|Fail
m1-linux-disk-1|events_claim_with_10000_done|10|611.795|623.845|623.627|6.493|631.903|631.903|631.903|1.04%|6.43%|Pass
m1-linux-disk-1|events_claim_with_100000_done|10|587.860|606.868|608.263|9.815|625.073|625.073|625.073|1.62%|16.74%|Fail
m1-linux-disk-1|events_dedup_duplicate_storm|10|2181.755|2259.017|2256.446|44.179|2356.021|2356.021|2356.021|1.96%|5.32%|Pass
m1-linux-disk-2|events_enqueue_claim_complete|10|6065.817|6141.696|6115.307|73.574|6283.291|6283.291|6283.291|1.20%|4.54%|Pass
m1-linux-disk-2|events_claim_with_0_done|10|564.396|1147.662|577.949|881.181|2440.781|2440.781|2440.781|76.78%|97.13%|Fail
m1-linux-disk-2|events_claim_with_10000_done|10|621.377|630.719|631.154|6.624|643.904|643.904|643.904|1.05%|8.18%|Pass
m1-linux-disk-2|events_claim_with_100000_done|10|610.287|630.346|616.908|32.832|718.727|718.727|718.727|5.21%|40.05%|Fail
m1-linux-disk-2|events_dedup_duplicate_storm|10|2263.196|2295.437|2286.295|31.050|2368.966|2368.966|2368.966|1.35%|1.53%|Pass
m1-linux-tmpfs-1|events_enqueue_claim_complete|10|510.797|514.295|512.923|3.622|522.961|522.961|522.961|0.70%|4.52%|Pass
m1-linux-tmpfs-1|events_claim_with_0_done|10|146.153|147.855|147.265|1.290|149.825|149.825|149.825|0.87%|10.20%|Fail
m1-linux-tmpfs-1|events_claim_with_10000_done|10|173.115|175.323|174.821|1.733|179.061|179.061|179.061|0.99%|3.75%|Pass
m1-linux-tmpfs-1|events_claim_with_100000_done|10|174.910|177.241|177.054|1.602|180.305|180.305|180.305|0.90%|5.68%|Pass
m1-linux-tmpfs-1|events_dedup_duplicate_storm|10|87.116|87.715|87.514|0.479|88.382|88.382|88.382|0.55%|0.82%|Pass
m1-linux-tmpfs-2|events_enqueue_claim_complete|10|518.649|521.815|522.103|2.565|525.611|525.611|525.611|0.49%|2.55%|Pass
m1-linux-tmpfs-2|events_claim_with_0_done|10|145.567|148.957|149.555|1.824|151.409|151.409|151.409|1.22%|4.92%|Pass
m1-linux-tmpfs-2|events_claim_with_10000_done|10|177.519|179.215|179.372|1.113|180.798|180.798|180.798|0.62%|3.86%|Pass
m1-linux-tmpfs-2|events_claim_with_100000_done|10|176.516|178.401|177.283|2.765|185.769|185.769|185.769|1.55%|6.50%|Pass
m1-linux-tmpfs-2|events_dedup_duplicate_storm|10|88.200|92.213|89.667|5.176|104.461|104.461|104.461|5.61%|33.11%|Fail
m1-rejected-1|events_enqueue_claim_complete|10|1682.938|1723.467|1701.801|44.478|1804.121|1804.121|1804.121|2.58%|5.20%|Pass
m1-rejected-1|events_claim_with_0_done|10|181.281|182.856|182.550|1.551|186.703|186.703|186.703|0.85%|2.82%|Pass
m1-rejected-1|events_claim_with_10000_done|10|227.368|241.609|231.410|25.294|303.266|303.266|303.266|10.47%|116.73%|Fail
m1-rejected-1|events_claim_with_100000_done|10|226.908|228.515|228.218|2.017|233.829|233.829|233.829|0.88%|3.03%|Pass
m1-rejected-1|events_dedup_duplicate_storm|10|441.920|610.462|458.742|345.923|1457.493|1457.493|1457.493|56.67%|56.67%|Fail
m1-rejected-2|events_enqueue_claim_complete|10|1668.110|1672.163|1671.440|4.694|1683.628|1683.628|1683.628|0.28%|0.85%|Pass
m1-rejected-2|events_claim_with_0_done|10|179.760|181.554|180.716|1.779|185.113|185.113|185.113|0.98%|1.49%|Pass
m1-rejected-2|events_claim_with_10000_done|10|228.598|245.138|230.540|47.012|378.899|378.899|378.899|19.18%|198.00%|Fail
m1-rejected-2|events_claim_with_100000_done|10|228.098|229.612|229.860|1.143|231.153|231.153|231.153|0.50%|8.26%|Pass
m1-rejected-2|events_dedup_duplicate_storm|10|444.989|570.350|455.047|240.647|1061.913|1061.913|1061.913|42.19%|42.19%|Fail
