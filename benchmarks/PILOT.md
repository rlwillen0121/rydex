# First Pi comparison

Three attempts per runner on the frozen `flatten-empty-parent-v1` fixture. All attempts started in fresh temporary directories and used the same Qwen4-35B-A3B B-Line endpoint at `http://127.0.0.1:8296/v1` with low requested reasoning effort. The reported time covers CLI launch through the external grade.

| Runner | Verified passes | End-to-end seconds | Median seconds | Median prompt tokens | Median uncached prompt tokens |
| --- | ---: | --- | ---: | ---: | ---: |
| Stock Pi 1.8.0 | 3/3 | 2.636, 3.665, 9.479 | 3.665 | 15,257 | 3,147 |
| Rust release build | 3/3 | 2.635, 3.034, 2.212 | 2.635 | 5,207 | 1,815 |

Prompt tokens are summed over model requests, including reported cache hits. The Rust runs each used five model requests and 579 completion tokens. Pi used between five and six requests and between 411 and 2,170 completion tokens.

This pilot compares the two products' tools and prompts on one repair. Cache hits varied. Rust requested greedy sampling. The run order was Pi, Rust, Rust, Pi, Pi, Rust.

Raw run outputs and traces were temporary local artifacts. The [fixture and grader](quick_patch.py) are available for new runs. See the [evaluation protocol](../SPEC.md) for the procedure and [workflow coverage](../PARITY.md#historical-benchmark-after-batched-edits) for a subsequent comparison.
