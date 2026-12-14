// Should get their own distinct frame var instances.
report var calls_seen: i32;
report var exits_seen: i32;

wasm:opcode:call:before {
    frame var n: i32;
    n = n + 1;
    calls_seen = calls_seen + n;
}

wasm:func:exit {
    frame var n: i32;
    n = n + 1;
    exits_seen = exits_seen + n;
}
