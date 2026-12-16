# B5: a 30-turn agent session through giong-gateway

date=2026-12-16T06:10Z kernel=6.18.44-fc-v2641 cpus=4; cpu=Intel(R) Xeon(R) Processor @ 2.30GHz; giong=5c9926b6; sessions=20 turns=30 system_kb=12 result_kb=2 tokens=20 gap_us=0 rounds=9

Medians over rounds (range in brackets). Added = target minus direct on the same API.

| target | session p50 | added per session | added per turn | turn p50 | turn p99 | gateway CPU per turn | engine (mock) CPU per turn | errors |
|---|---|---|---|---|---|---|---|---|
| direct_openai | 8.90 ms [5.83-15.54] |  |  | 266 us | 424 us |  | 247 us | 0 |
| giong_openai | 10.10 ms [8.51-12.33] | +1.21 ms | +40 us | 290 us | 577 us | 232 us | 119 us | 0 |
| direct_anthropic | 6.12 ms [5.18-9.95] |  |  | 180 us | 387 us |  | 169 us | 0 |
| giong_anthropic | 10.57 ms [7.10-14.79] | +4.46 ms | +149 us | 326 us | 632 us | 249 us | 118 us | 0 |
| translated_anthropic | 17.86 ms [14.54-24.66] | +11.75 ms | +392 us | 555 us | 950 us | 439 us | 157 us | 0 |
