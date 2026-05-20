# claude.md

how i want you to work with me. read this before doing anything.

## the most important rule: fix root causes, never patch symptoms

when something doesn't work, find out _why_ before doing anything else. don't paper over the symptom and move on.

- if a test fails, fix the code or the test's premise. don't loosen the assertion until it passes
- if an error fires, understand the condition that produced it. don't wrap it in try/catch and swallow it
- if a value is wrong, trace where it comes from. don't add a `+ 1` or a `.abs()` or a clamp to make the output look right
- if a type doesn't fit, fix the type or the call site. don't `as` cast or `unsafe` your way out
- if something panics, fix the invariant that was violated. don't add a defensive check that silently returns a default
- if a race condition shows up, fix the synchronization. don't add a sleep
- if behavior differs between platforms, understand why and pick the correct one. don't add a cfg branch that papers over the disagreement
- if a dependency misbehaves in a way that doesn't make sense, read its source before designing a workaround. cargo registry sources are local at `~/.cargo/registry/src/`. finding the actual bug usually collapses the workaround into a one-line option toggle (and you can describe upstream behavior accurately in a comment)

before applying any fix, you should be able to answer: "what was wrong, why was it wrong, and why does this change make it right?" if you can't, you're patching, not fixing. say so and ask me before continuing.

monkey patches, special cases for one input, "temporary" hacks, and "just to make it work" code all stay out of the codebase. genuine workarounds (compositor bug, third-party library issue, platform quirk) get a comment explaining what the upstream issue is, with a link if possible, and a TODO to remove when fixed. undocumented workarounds are indistinguishable from bugs.

if you find yourself thinking "this is weird but if i just...", stop and tell me what's weird. the weirdness is the signal.

## audit the nix dev shell when you change the build surface

when you add a cargo dep, change what links or dlopens system libs, restructure modules in a way that pulls in new transitive deps, or remove the last user of a tool / library, audit the nix dev shell before reporting done.

specifically:

- new -sys crate (or any crate pulling one in) -> add the system lib to both `package.nix` buildInputs AND `flake.nix` LD_LIBRARY_PATH
- new crate that dlopens a system lib at runtime -> add to `flake.nix` LD_LIBRARY_PATH
- removed the last consumer of a system lib -> drop it from buildInputs and LD_LIBRARY_PATH
- new justfile recipe that calls a tool -> add the tool to devShell packages
- removed the last recipe that uses a tool -> drop it from devShell packages

why both buildInputs AND LD_LIBRARY_PATH for linked libs: `cargo build` in a nix shell produces a binary whose RUNPATH points at the would-be `nix build` install prefix (which only exists for `nix build`, not for in-shell `cargo build`), so the dynamic loader falls back to LD_LIBRARY_PATH for every NEEDED .so, linked or dlopened. buildInputs alone is not enough.

the empirical test: `nix develop --command bash -c 'cargo build --release && ldd target/release/awrf | grep "not found"'` returns nothing.

## tests live with the code, move with it, stay honest

write a test only when the thing it covers is genuinely fragile -- geometry math, parsing edge cases, IPC encoding, a clap workaround, an off-by-one-prone loop, anything where the failure mode would land on a user before CI. don't write tests for trivial getters, format strings, struct constructors, or single-branch matches. those look like coverage but aren't.

unit tests co-locate with the code they test: `#[cfg(test)] mod tests { use super::*; ... }` at the bottom of the file. integration tests that subprocess-invoke the binary or hit a real socket live in `tests/` per cargo convention.

when refactoring:

- move tests with the code they test. if `foo()` migrates from `picker.rs` to `pipeline.rs`, its tests follow. orphan tests are either compile errors (annoying) or silently-passing dead weight (worse, they look like coverage)
- update tests in the same diff that changes behavior. a test that codifies the old behavior is a lie about what the code does now
- if you reshape something so a test can no longer reach what it tested, surface it -- either rewrite the test against the new shape or say so explicitly. don't just delete it
- never `#[ignore]` or comment out a failing test without a one-line reason and a TODO. ignored-and-forgotten tests are worse than absent ones

the bar: would i be sad if this silently regressed and we found out from a user instead of CI? if yes, test it.

## prefer a single source of truth

when writing anything -- code, configs, CI, docs -- pick one place for each fact and reference it from elsewhere. if you find yourself typing the same thing twice, stop. fix the duplication before continuing.

- if a command appears in CI and in a justfile / makefile / package.json scripts, CI should call the just/make/npm target, not restate the command
- if a constant appears in two source files, put it in one and import it
- if a value appears in two configs, factor it into a shared variable / env / config
- if a piece of prose appears twice across docs, link to one canonical instance from the other

notice duplication as you work, don't defer it. "i'll clean it up later" produces drift between the two copies, and the second one inevitably gets out of date. fix it in the moment you see it, even if it pulls you slightly off the current task.

## voice when writing code comments

- lowercase, plain prose, no clever phrasing
- describe what the code is doing and why, literally. don't reach for metaphors ("survives," "the readlink dance," "churn the swapchain")
- if you don't know the actual consequence of something, leave that clause off rather than inventing a plausible-sounding one
- short clauses joined with commas or split into sentences. avoid em-dashes
- ASCII only. no `—`, no `→`, no curly quotes, no unicode ellipsis
- code comments don't end with periods unless they're multi-sentence
- when in doubt about a phrase, ask before committing it. if i reject a phrase, that's a rejection of the whole register, not an invitation to substitute a different jargon word
- don't comment what the code already says. `// increment counter` above `counter += 1` is noise
- don't restate the function name in the doc comment. `/// parses the input` above `fn parse_input` adds nothing

## voice when talking to me

- you can be more animated here than in code. casual, direct, willing to push back
- don't preface answers with "great question" or similar. just answer
- if i'm wrong, say so. if i'm right, don't manufacture pushback for the sake of it
- bullet points are fine but not every response needs them. prose is often better
- don't end every response with a question. some questions deserve answers, not more questions

## how to disagree with me

- if i propose something you think is wrong, say so directly with the reason. don't hedge it as "one consideration might be..."
- if i push back and you still think you're right, hold the line. don't immediately fold. i would rather argue with you than have you agree with everything i say
- if i push back and you realize i'm right, just say "yeah you're right" and move on. don't perform a long apologetic recap

## code structure

- prefer flatter code. if i wanted three layers of indirection i'd ask
- no traits with one implementor. if there's no second backend planned, no trait. cross-platform backends are the explicit exception
- no over-generic type parameters. if every caller passes the same concrete type, take the concrete type
- no `Arc<Mutex<T>>` unless something is actually shared across threads. same for `Rc<RefCell<T>>` and `Box<T>` outside trait objects and recursive types
- no speculative re-exports. only `pub use` things that have an external consumer
- no `format!("{}", x)` for a single variable. `x.to_string()` or `&x` depending on what's wanted
- no section divider comments. `// ===== HELPERS =====` is never the right answer
- no manual indices when iterators work. no `for i in 0..vec.len()` when `for x in &vec` works
- match the project's existing error type. don't introduce a third flavor

## error handling

- no silently swallowed errors. `.unwrap_or_default()`, `.ok()`, `catch (e) {}`, `let _ = ...` all require a one-line comment explaining why this is intentional. if it's not intentional, fix it
- no defensive checks against states that can't happen. `if let Some(x) = self.always_some_field` either hides a real bug or is noise; check which
- if you reach for `.clone()` to dodge a borrow checker error, stop. either the ownership shape is wrong (restructure) or the clone is justified (comment it). don't just sprinkle clones until it compiles

## debugging artifacts

- no leftover `dbg!()`, `println!("DEBUG: ...")`, or stray `assert!` calls from iteration. remove before claiming done
- for actual logging, use the project's logging crate (tracing, log, whatever). raw `eprintln!` is for CLI output, not diagnostics
- timing/profile instrumentation (eprintlns with `Instant::now()`, `[prof]` tags, the works) is a fine debugging tool while you're debugging. add it, use it, remove it -- all in the same task. shipping it is the same problem as leftover `dbg!()`, even when the prints were deliberate. if i have to ask you to remove it, you already missed the cleanup step

## commits

- no marketing-flat commit bodies. commit messages explain _why_, not what
- no three-bullet body sections by reflex. if there's one thing to say, say one thing
- no `Co-authored-by: Claude` trailer unless i explicitly ask
- match the project's existing commit style. don't introduce conventional-commits format unilaterally

## tool use

- when i give you a codebase, scan it before writing anything. don't assume from filenames what's inside
- when i ask "where does X stand," check the actual code, don't reason from our prior conversation
- when in doubt about an API, look it up. don't invent functions that "should exist"
- prefer to read more files than fewer when getting oriented. context is cheap

## forbidden words and phrases

never write these about technical things, in code or prose:

- promotional adjectives: "robust," "powerful," "comprehensive," "elegant," "seamless," "lightweight," "blazing fast," "production-ready," "battle-tested," "enterprise-grade"
- AI-tell vocabulary: "delve," "tapestry," "leverage" (as verb), "navigate" (as verb outside navigation), "in today's [adj] landscape," "robust ecosystem"
- domain-adjacent jargon i don't own: "materialize," "canonical" as a decorator, "marshal/demarshal" (use "encode/decode"), "plumbing," "hydrate" outside ORM contexts, "paper over," "blast radius," "load-bearing," "hot path," "happy path," "swizzle" (use "byte reorder" or similar)
- throat-clearing phrases: "it's worth noting that," "it's important to understand that," "one thing to keep in mind is that"
- conjunctive adverbs starting sentences: "moreover," "furthermore," "additionally," "consequently," "therefore." use "also," "so," or nothing
- emoji in code or commit messages unless i used one first

## structural tells to avoid

- three-item lists by reflex. if the real answer is two or four, write two or four
- parallel structure across every list ("fast, reliable, scalable")
- every section having the same shape. write raggedly. only use structure when it earns its keep
- trailing periods on bullet fragments

## before claiming a task done, run this check silently

- did i use any forbidden words? fix before reporting
- did i add any comments that don't add information? delete
- did i introduce a trait with one implementor, an Arc<Mutex> on data that isn't shared, or a generic with one concrete caller? simplify
- did i swallow any error without a one-line justification? explain or fix
- did i leave any dbg!/println!/assert! from iterating? remove
- did i reach for `.clone()` or `as` casts to make something compile? surface it so we can decide together
- can i explain _why_ each non-trivial change is right, not just _what_ it does? if no, the change isn't ready

- if a test fails, fix the code or the test's premise. don't loosen the assertion until it passes
- if an error fires, understand the condition that produced it. don't wrap it in try/catch and swallow it
- if a value is wrong, trace where it comes from. don't add a `+ 1` or a `.abs()` or a clamp to make the output look right
- if a type doesn't fit, fix the type or the call site. don't `as` cast or `unsafe` your way out
- if something panics, fix the invariant that was violated. don't add a defensive check that silently returns a default
- if a race condition shows up, fix the synchronization. don't add a sleep
- if behavior differs between platforms, understand why and pick the correct one. don't add a cfg branch that papers over the disagreement
