;; @instrument
(module
    (func $bar)
    (func $foo (export "foo")
        call $bar
        call $bar
        call $bar)
    (memory (;0;) 1)
)

;; WHAMM --> var trace: i32; wasm:opcode:call:before { frame var c: i32; c++; trace = trace * 10 + c; }
(assert_return (invoke "foo"))
(assert_return (invoke "foo"))
(assert_return (invoke "__whamm_get_trace") (i32.const 123123))
