// `frame` slots are zero-initialized by the engine on each frame entry, so an
// explicit initializer cannot be honored and must be rejected at compile time.
wasm:func:exit {
    frame var n: i32 = 5;
    n = n + 1;
}
