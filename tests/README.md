# Gargo Test Suite

## Test Categories

### 1. Performance Tests (`render_performance_test.rs`)

Ensures that methods called every frame complete quickly enough to maintain 60 FPS.

```bash
cargo test --test render_performance_test
```

**What it tests:**
- `status_bar_path()` - Must be nearly instant (cached)
- `display_name()` - Must complete in < 16ms for 1000 calls
- Scratch buffer operations - Must be even faster

**Why:** The render loop runs at ~60 FPS with a 16ms frame budget. Slow methods will block keyboard input.

### 2. Static Analysis Tests (`no_blocking_in_hot_paths.rs`)

Scans source code for blocking operations in render paths.

```bash
cargo test --test no_blocking_in_hot_paths
```

**What it detects:**
- `Command::new()` - Process spawning
- `File::open()` - Blocking I/O
- `thread::sleep()` - Thread blocking
- Network operations
- Other blocking syscalls

**Where it looks:**
- `src/ui/views/status_bar.rs`
- `src/ui/views/notification_bar.rs`
- `src/ui/views/text_view.rs`
- `src/ui/framework/compositor.rs`
- `src/ui/overlays/command_helper.rs`

**Why:** Blocking operations in these files will freeze the editor.

### 3. Action Routing Tests (`action_routing_test.rs`)

Tests keyboard event routing and action dispatch.

```bash
cargo test --test action_routing_test
```

### 4. Render Snapshot E2E (`render_snapshot_e2e.rs`)

Headless terminal render snapshots for core editor frames.

```bash
cargo test --test render_snapshot_e2e
```

**What it tests:**
- Scratch baseline frame
- Basic multiline rendering with status/cursor info
- Insert mode frame rendering

**Fixture update mode:**
```bash
UPDATE_RENDER_FIXTURES=1 cargo test --test render_snapshot_e2e
```

### 5. Real TypeScript LSP E2E (`real_typescript_lsp_e2e.rs`)

The real-server test is ignored by default because language servers remain
external dependencies. Install the server outside the repository so the test
does not create a workspace `node_modules` directory:

```bash
npm install --prefix /tmp/gargo-typescript-lsp-e2e \
  typescript@6.0.3 typescript-language-server@5.3.0
```

Then run the ignored test with an explicit executable path:

```bash
GARGO_TYPESCRIPT_LANGUAGE_SERVER=/tmp/gargo-typescript-lsp-e2e/node_modules/.bin/typescript-language-server \
  cargo test --test real_typescript_lsp_e2e -- --ignored --nocapture
```

It launches the real server over stdio and verifies initialize/capability
negotiation, the `javascriptreact` and `typescriptreact` `didOpen` wire IDs,
String member completion, hover, cross-file definition, push diagnostics, and
graceful shutdown. Normal `cargo test` runs report it as ignored and require no
Node.js installation.

### 6. Real Java LSP E2E (`java_lsp_e2e.rs`)

This opt-in test launches a real Eclipse JDT Language Server through Gargo's
stdio client. It waits for project diagnostics, then verifies Java completion,
hover, definition navigation, and graceful shutdown. It is ignored in the
normal suite because the server and JDK are external dependencies.

JDT LS currently requires Java 21 or newer. The launcher also requires Python
3.9 or newer. Install a milestone from the
[official JDT LS distribution](https://download.eclipse.org/jdtls/milestones/)
and give each invocation its own workspace data directory; the test supplies
that final `-data` argument automatically.

The following Linux x86-64 setup is the exact external-tool matrix verified on
2026-08-13: Eclipse Temurin `21.0.12+8` and JDT LS `1.60.0`. Both archives and
their extracted contents stay under `/tmp`, outside the repository. The JDK
URL is pinned to its immutable release asset rather than Adoptium's mutable
`latest/21` endpoint.

```bash
curl -fL \
  'https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.12%2B8/OpenJDK21U-jdk_x64_linux_hotspot_21.0.12_8.tar.gz' \
  -o /tmp/gargo-jdk21.tar.gz
curl -fL \
  'https://download.eclipse.org/jdtls/milestones/1.60.0/jdt-language-server-1.60.0-202606262232.tar.gz' \
  -o /tmp/gargo-jdtls.tar.gz

printf '%s  %s\n' \
  e4446ff06a276155697597cc0f1b15da004ff083f4964a35271ecee567177370 \
  /tmp/gargo-jdk21.tar.gz | sha256sum -c -
printf '%s  %s\n' \
  e94c303d8198f977930803582738771fd18c52c5492878410bf222b1aa81ef1d \
  /tmp/gargo-jdtls.tar.gz | sha256sum -c -

mkdir -p /tmp/gargo-jdk21 /tmp/gargo-jdtls
tar -xzf /tmp/gargo-jdk21.tar.gz \
  -C /tmp/gargo-jdk21 --strip-components=1
tar -xzf /tmp/gargo-jdtls.tar.gz -C /tmp/gargo-jdtls
```

```bash
GARGO_JDTLS_COMMAND=/tmp/gargo-jdtls/bin/jdtls \
GARGO_JDTLS_JAVA_HOME=/tmp/gargo-jdk21 \
cargo test --test java_lsp_e2e \
  real_jdtls_completes_diagnoses_hovers_and_navigates_java \
  -- --ignored --nocapture
```

Optional overrides:

- `GARGO_JDTLS_ARGS_JSON`: JSON string array of launcher arguments, inserted
  before the generated `-data` pair. This can launch JDT LS through `java`
  directly by setting the command and the complete upstream JVM/launcher args.
- `GARGO_JDTLS_E2E_TIMEOUT_SECS`: initialize, import, and feature deadline;
  defaults to 120 seconds.
- `GARGO_JDTLS_JAVA_HOME`: forwarded to the server as `JAVA_HOME`. If omitted,
  the launcher inherits the test process environment.

See the upstream
[installation and command-line documentation](https://github.com/eclipse-jdtls/eclipse.jdt.ls#installation)
for the current JDK requirement and launcher options.

## Running All Tests

```bash
# All tests
cargo test

# E2E/integration-focused script
tests/test-e2e.sh

# Just performance tests
cargo test performance

# Just blocking operation checks
cargo test blocking

# With output
cargo test -- --nocapture

# Specific test
cargo test test_status_bar_path_is_fast
```

## Adding New Tests

When adding code to hot paths:

1. **Add a performance test** if you're adding a new method called from render:
   ```rust
   #[test]
   fn test_my_new_method_is_fast() {
       let start = Instant::now();
       for _ in 0..1000 {
           my_new_method();
       }
       assert!(start.elapsed().as_millis() < 16);
   }
   ```

2. **Update `HOT_PATH_FILES`** if you create a new UI component:
   ```rust
   const HOT_PATH_FILES: &[&str] = &[
       "src/ui/views/my_new_component.rs",  // Add here
       // ...
   ];
   ```

3. **Run tests before committing:**
   ```bash
   cargo test --test render_performance_test
   cargo test --test no_blocking_in_hot_paths
   ```

## CI Integration

These tests run automatically on:
- Every pull request
- Every push to main

See `.github/workflows/performance-checks.yml`

## Troubleshooting

**Test fails with "Blocking operation detected":**
- Check the file and line number in the error
- Move the blocking operation out of the render method
- Cache the result instead of computing it every frame
- See `docs/PERFORMANCE_RULES.md` for patterns

**Test fails with "took Xms":**
- Profile the method to find the slow part
- Cache expensive computations
- Use references instead of cloning
- See if you can avoid the work entirely
