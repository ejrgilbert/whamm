;; @instrument
(module
    (func (export "run") (local $i i32)
        (loop $l
            local.get $i
            i32.const 1
            i32.add        ;; probe fires here, once per loop iteration
            local.set $i
            local.get $i
            i32.const 3
            i32.lt_s
            br_if $l))
)

;; WHAMM --> var acc: i32; wasm:opcode:i32.add:before { var b: i32; b = b + 1; acc = b; }
(assert_return (invoke "run"))
(assert_return (invoke "__whamm_get_acc") (i32.const 1))
