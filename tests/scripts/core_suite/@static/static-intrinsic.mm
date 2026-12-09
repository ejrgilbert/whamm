var psize: u32 = @static page_size(0);

wasm:opcode:drop:before {
    report var size: u32;
    size = psize;
}
