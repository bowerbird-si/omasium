```rust
let policy = memory_reclaim_v2::Policy::default();
let frozen = state.tick_lifecycle(now_ms, &policy);
assert_eq!(frozen.frozen_tabs.len(), 3);
```
