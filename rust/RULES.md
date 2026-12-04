# Port rules

Behavior the port must keep exactly, learned from corrections. Every agent prompt rust-anything writes includes these rules. Edit them by hand, or add one with `rust-anything rules --add`.

- Before porting each unit, check the Rust standard library, existing workspace dependencies, and crates.io for equivalent functionality. Prefer an existing implementation when it preserves recorded behavior and supported platforms. Among suitable crates, favor maintained crates with few or no enabled transitive dependencies, and check default features. Document the choice and why any custom code is needed.
- Before adding any custom desktop-client code, check the Craft repositories for an existing implementation, reusable crate, widget, or platform integration. Start with Craft Anything, craft-libs, and PhotoCraft. Reuse a compatible implementation when it fits. When custom code is needed, record which paths or symbols you checked and the specific gap in the change description.
