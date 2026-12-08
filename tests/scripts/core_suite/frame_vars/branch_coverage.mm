// How many function invocations actually branch at br_if?
report var branching_invocations: i32;

frame var branched: i32;
wasm:opcode:br_if:before {
    if (arg0 != 0) {
        branched = 1;
    }
}
wasm:func:exit {
    if (branched == 1) {
        branching_invocations++;
    }
}
