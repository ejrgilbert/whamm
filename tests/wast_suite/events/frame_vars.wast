;; Test `frame` variables: per-invocation Wasm locals shared across probes.

;; @instrument
(module
    ;; bar: leaf, no calls
    (func $bar)
    ;; foo: makes two calls (to bar)
    (func $foo
        call $bar
        call $bar)
    ;; run: makes two calls (to foo)
    (func $run (export "run")
        call $foo
        call $foo)
    (memory (;0;) 1)
)

;; WHAMM --> var observed: i32; frame var n: i32; wasm:opcode:call:before { n++; } wasm:func:exit { observed = observed + n; }
(assert_return (invoke "run"))
(assert_return (invoke "__whamm_get_observed") (i32.const 6))
