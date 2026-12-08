report var sampled: i32;
wasm:opcode:loop:back_edge {
    frame var n: i32;
    n++;
    if (n % 2 == 0) {  // sample every other one
        sampled++;
    }
}
