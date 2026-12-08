-- Prints latency percentiles in microseconds for run.sh.
done = function(summary, latency, requests)
  io.write(string.format("LAT p50=%d p90=%d p99=%d p999=%d max=%d\n",
    latency:percentile(50), latency:percentile(90), latency:percentile(99),
    latency:percentile(99.9), latency.max))
end
