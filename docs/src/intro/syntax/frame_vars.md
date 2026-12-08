# `frame` Variables #

A `frame` variable is a scratch value that belongs to a single function invocation (lives on its frame).
Every time a function is called it gets its own fresh `frame` variable, and probes that fire during that call can read and write it.
Once the call returns, the value is gone and the next call starts fresh.

Why not just use a regular (global) variable?
A global is a single value shared by the whole program.
If a function calls itself (recursion), every nested call would scribble over that one global and clobber each other.
A `frame` variable avoids this, because each call gets its own copy.

Note that you cannot mark a variable both `frame` and `report`/`unshared`. This is because `report`/`unshared` variables keep their value live across the whole program, while a `frame` variable resets on every call.

## The effects of declared scope ##

Where you declare a `frame` variable decides _who shares it_:

- **In script-global scope**: shared by **every probe** that fires during a call. Use this when different probes need to hand information to each other within the same call.
- **In probe-local scope** (inside a probe body): private to **that one probe**, but still one fresh copy per call (shared across that probe's firings within the call). Use this when a single probe needs to remember something from one firing to the next _during the same call_.

Either way, the value resets on every new call of the function.

## Example: a script-level `frame` variable (timing) ##

A classic use is timing how long each function call takes.
One probe stamps the start time on entry; another reads it back on exit.
They share the same per-call `start`, so the measurement is correct even when a function is recursive or re-entrant since each active call keeps its own start time.

```
use time;

report var total_time: map<u32, u64>;    // total time spent in each function

frame var start: u64;                    // when THIS call began (one per call)
wasm:func:entry {
    start = time.now();     // get the current time from the user lib
}
wasm:func:exit {
    // `start` is this call's own stamp from the probe above
    total_time[fid] = total_time[fid] + (time.now() - start);
}
```

If `start` were a global, an inner (nested) call would overwrite it before the outer call reached its `exit`, and the outer call would report nonsense.
A `frame` variable gives each call its own `start`, so the math stays correct.

## Example: a probe-level `frame` variable (sampling) ##

To keep instrumentation overhead down, a probe can use _sampling_ to act on only every Nth occurrence.
Since a `frame` counter restarts at `0` on each call, it does the counting _per call_: you take one sample for every N events _within a single call_ (handy for a hot loop that runs an opcode many times per call).

```
report var samples: i32;

wasm:opcode:call:before {
    frame var n: i32;        // private to this probe, one fresh counter per call
    n++;
    if (n % 1000 == 0) {
        samples++;           // record only every 1000th occurrence within this call
    }
}
```

Because `n` resets to `0` with each call, the "every 1000th" is counted within that call.
Note that a regular global counter would instead sample every 1000th event across the whole program, ignoring call boundaries.
Plus, since `n` is declared inside the probe body, no other probe can touch it.
