wasm::br:before /
    fid == 27 ||        // calc
    fid == 28           // print_x
/ {
    report unshared var was_taken: i32;
    // branch always taken for `br`
    was_taken++;
}

wasm::br_if:before /
    fid == 27 ||        // calc
    fid == 28           // print_x
/ {
    report unshared var was_taken: i32;
    report unshared var not_taken: i32;

    // which branch was taken?
    if (arg0 != 0) {
        was_taken++;
    } else {
        not_taken++;
    }
}
