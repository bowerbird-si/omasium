# Struct BrowserState

Source: https://docs.rs/omasium-core/0.1.0/omasium_core/struct.BrowserState.html

# Struct `BrowserState`

```rust
pub struct BrowserState<C: Clock> {
    pub clock: C,
}
```

Manages windows, tabs, and `memory_reclaim_v2` lifecycle transitions without spawning a display server.

> [!NOTE]
> All transitions are deterministic when driven by `FakeClock`.

## Example

````markdown
Use fenced blocks inside docs:
```rust
let state = BrowserState::new(clock);
```
````

> [!WARNING]
> Never mutate profile boundaries for already-open tabs during config reload.

## Lifecycle Tiers

| Tier        | Renderer      | Est. RAM |
| :---------- | :-----------: | -------: |
| `T0 Active` | Live GPU      | 90 MiB   |
| `T3 Frozen` | Frozen        | 18 MiB   |
| `T5 Cold`   | Metadata only | 0 MiB    |
