;; @instrument
(module
    (func (export "_start")
        i32.const 1
        drop)
)

;; WHAMM --> var leaked: i32; wasm:opcode:i32.const:before { var a: i32; a = 99; } wasm:opcode:drop:before { var b: i32; b = b + 1; leaked = b; }
(assert_return (invoke "_start"))
(assert_return (invoke "__whamm_get_leaked") (i32.const 1))
