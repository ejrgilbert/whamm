{
    report var hits: i32;

    wasm:opcode:br_if:before {
        // in-probe block: `one` is scoped to this block
        {
            var one: i32;
            one = 1;
            hits = hits + one;
        }
    }
    wasm:func:exit {
        if (hits > 0) {
            hits = hits + 1;
        }
    }
}
