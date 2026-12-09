{
    {
        // report var declared two scopes deep; only this scope's probe uses it
        report var deep_hits: i32;
        wasm:opcode:br_if:before {
            deep_hits = deep_hits + 1;
        }
        {
            // report var declared a further scope deeper (sibling-free, nested)
            report var deeper_hits: i32;
            wasm:func:exit {
                deeper_hits = deeper_hits + 1;
            }
        }
    }
}
