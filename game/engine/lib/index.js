const PORTRAIT_W = 390, PORTRAIT_H = 693;
const LANDSCAPE_W = 693, LANDSCAPE_H = 390;
// Mirrors `Manifest::sole_view()` in core: prefer `views.main`, otherwise the
// first view in sorted key order. Falls back to `"9:16"` if the manifest is
// missing a views map entirely.
// eslint-disable-next-line @typescript-eslint/no-explicit-any
function aspectRatioFromManifest(manifest) {
    const views = manifest?.views;
    if (!views || typeof views !== 'object')
        return '9:16';
    if (views.main?.aspectRatio)
        return views.main.aspectRatio;
    for (const key of Object.keys(views).sort()) {
        if (views[key]?.aspectRatio)
            return views[key].aspectRatio;
    }
    return '9:16';
}
// eslint-disable-next-line @typescript-eslint/no-explicit-any
let _wasm = null;
/**
 * Initialize the WASM engine module. Must be called once before createGame().
 *
 * @param wasmUrl - URL or path to `gargantua_web_bg.wasm`.
 *   Omit when using a bundler that resolves `import.meta.url` (Vite, webpack 5).
 *   For static hosting, pass the URL where you serve the .wasm file.
 */
export async function init(wasmUrl) {
    if (_wasm)
        return;
    // Dynamic import — lets bundlers code-split; resolves at runtime for static hosting.
    _wasm = await import('../wasm/gargantua_web.js');
    await _wasm.default(wasmUrl);
}
/**
 * Validate a .gg tar bundle without loading it.
 * Returns structured errors and warnings covering manifest, Lua syntax,
 * API usage, phase violations, and file structure.
 */
export function validateBundle(bundle) {
    if (!_wasm)
        throw new Error('Call init() first');
    const tar = bundle instanceof ArrayBuffer ? new Uint8Array(bundle) : bundle;
    return JSON.parse(_wasm.validate_bundle(tar));
}
/**
 * Analyze a .gg tar bundle and extract comprehensive metadata:
 * manifest fields, file listing, sprites, fonts, controls, capabilities, etc.
 */
export function analyzeBundle(bundle) {
    if (!_wasm)
        throw new Error('Call init() first');
    const tar = bundle instanceof ArrayBuffer ? new Uint8Array(bundle) : bundle;
    return JSON.parse(_wasm.analyze_bundle(tar));
}
/**
 * Parse a manifest.json string and return structured metadata.
 * No engine instance or bundle loading required — pure parsing.
 *
 * Returns: { id, name, type, aspectRatio, backgroundColor, fonts, sprites,
 *            audio, hasControls, universe, coverImage }
 *
 * Throws on invalid JSON or missing required fields (id, name).
 */
export function loadBundleManifest(json) {
    if (!_wasm)
        throw new Error('Call init() first');
    return _wasm.loadBundleManifest(json);
}
/**
 * Create a game instance from a canvas and a .gg tar bundle.
 *
 * Handles engine creation, audio, font loading, input wiring, and the game loop.
 * Call `.start()` on the returned Game to begin.
 */
export async function createGame(canvas, bundle, options = {}) {
    if (!_wasm)
        throw new Error('Call init() before createGame()');
    const tar = bundle instanceof ArrayBuffer ? new Uint8Array(bundle) : bundle;
    // --- Manifest ---
    const manifest = JSON.parse(readTarEntry(tar, 'manifest.json') ?? '{}');
    const landscape = aspectRatioFromManifest(manifest) === '16:9';
    const vw = landscape ? LANDSCAPE_W : PORTRAIT_W;
    const vh = landscape ? LANDSCAPE_H : PORTRAIT_H;
    // WASM engine needs a canvas ID
    if (!canvas.id)
        canvas.id = `gg-${Math.random().toString(36).slice(2, 8)}`;
    const engine = await _wasm.Engine.create(canvas.id, vw, vh);
    // --- Canvas resize (DPR-aware, clamped to WebGL max texture) ---
    // Track virtual dimensions (may change with matchCanvasAspect)
    let currentVw = vw;
    let currentVh = vh;
    const resize = () => {
        const dpr = window.devicePixelRatio || 1;
        const rect = canvas.getBoundingClientRect();
        const rawW = Math.floor(rect.width * dpr);
        const rawH = Math.floor(rect.height * dpr);
        // WebGL2 guarantees MAX_TEXTURE_SIZE >= 2048; use it as the safe default.
        // wgpu's surface.configure panics if either dimension exceeds this.
        // Host can override via `options.maxTextureSize` on devices known to
        // support larger textures (most modern GPUs support 4096+).
        const maxTex = options.maxTextureSize ?? 2048;
        const clamp = Math.min(1, maxTex / Math.max(rawW, rawH));
        const pw = Math.floor(rawW * clamp);
        const ph = Math.floor(rawH * clamp);
        if (canvas.width !== pw || canvas.height !== ph) {
            canvas.width = pw;
            canvas.height = ph;
            engine.resize(pw, ph);
            // Set virtual size to physical pixels for 1:1 rendering (no upscaling)
            if (options.matchCanvasAspect && pw > 0 && ph > 0) {
                if (pw !== currentVw || ph !== currentVh) {
                    currentVw = pw;
                    currentVh = ph;
                    engine.set_virtual_size(pw, ph);
                }
            }
            else {
                // Explicit DPR for crisp text on HiDPI displays (accounts for texture clamping)
                engine.set_dpr(pw / currentVw);
            }
        }
    };
    resize();
    // --- Audio ---
    let audioCtx = null;
    let audioProc = null;
    if (options.audio !== false) {
        try {
            audioCtx = new AudioContext({ sampleRate: 44100 });
            const ao = engine.create_audio_output();
            audioProc = audioCtx.createScriptProcessor(2048, 0, 1);
            audioProc.onaudioprocess = (e) => {
                e.outputBuffer.getChannelData(0).set(ao.fill(e.outputBuffer.length));
            };
            audioProc.connect(audioCtx.destination);
        }
        catch { /* audio unavailable */ }
    }
    const resumeAudio = () => {
        if (audioCtx?.state === 'suspended')
            audioCtx.resume();
    };
    // --- Capability bridges ---
    // Register any caller-supplied capability handlers *before* load_bundle_tar
    // so manifest `requires` validation and the engine's `fonts` override both
    // see them during boot.
    const capabilityHandles = [];
    if (options.capabilities) {
        for (const [capName, entry] of Object.entries(options.capabilities)) {
            const { handler, methods } = normalizeCapabilityEntry(entry);
            const methodsJson = methods ? JSON.stringify(methods) : null;
            const handleId = engine.register_capability(capName, methodsJson, (requestId, cap, method, argsJson) => {
                dispatchCapabilityRequest(engine, handleId, requestId, cap, method, argsJson, handler);
            });
            capabilityHandles.push(handleId);
        }
    }
    // --- Style contract (must be applied before load_bundle_tar) ---
    // Tracked so setStyleContract() can route post-boot calls through the
    // live-swap path (update_style_contract_json) instead of the initial
    // set path (which nils gg.graphics.* setters on every call).
    let styleLocked = false;
    if (options.styleContract) {
        engine.set_style_contract_json(JSON.stringify(options.styleContract));
        styleLocked = true;
    }
    // --- Load bundle ---
    // RFC 0004: `view` selects which manifest view to mount. Undefined lets the
    // engine pick (prefers "main", else the first declared view) — matches
    // single-view fallback in `Manifest::sole_view()`.
    if (options.view !== undefined) {
        engine.load_bundle_tar_with_view(tar, options.view, options.data ?? null, null);
    }
    else {
        engine.load_bundle_tar(tar, options.data ?? null, null);
    }
    resize();
    // --- Input detection ---
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    let ctrls = { left: null, right: null };
    try {
        ctrls = JSON.parse(engine.controls_json());
    }
    catch { /* no controls */ }
    const hasLeftStick = ctrls.left?.type === 'stick' || ctrls.left?.type === 'stick_with_buttons';
    const hasRightStick = ctrls.right?.type === 'stick' || ctrls.right?.type === 'stick_with_buttons';
    const buttons = [];
    for (const side of [ctrls.left, ctrls.right]) {
        if (side?.buttons)
            buttons.push(...side.buttons);
    }
    const usesSwipe = /getSwipe\s*\(/.test((readTarEntry(tar, 'env.lua') ?? '') + (readTarEntry(tar, 'render.lua') ?? ''));
    // --- Event listeners (AbortController for clean teardown) ---
    const ac = new AbortController();
    const sig = ac.signal;
    // Live virtual dims: matchCanvasAspect rewrites the virtual size after
    // setup, so input conversion must read the CURRENT size, not a snapshot.
    const liveDims = { get vw() { return currentVw; }, get vh() { return currentVh; } };
    setupMouseInput(canvas, engine, liveDims, resumeAudio, sig);
    setupTouchInput(canvas, engine, liveDims, resumeAudio, sig);
    if (options.wheel !== false) {
        setupWheelInput(canvas, engine, liveDims, sig);
    }
    if (options.keyboard !== false) {
        setupKeyboardInput(engine, vw, vh, hasLeftStick, hasRightStick, buttons, usesSwipe, sig);
    }
    // Resize watcher — JS-side ResizeObserver by default. Hosts that prefer
    // the wasm-side observer (engine.auto_resize — keeps size tracking on
    // the native side without the JS→Rust hop per resize event) can opt in
    // via `options.wasmAutoResize`.
    if (options.wasmAutoResize) {
        engine.auto_resize();
        sig.addEventListener('abort', () => engine.stop_auto_resize());
    }
    else {
        const resizeObs = new ResizeObserver(() => resize());
        resizeObs.observe(canvas);
        sig.addEventListener('abort', () => resizeObs.disconnect());
    }
    // --- Game loop ---
    let animFrame = 0;
    let lastTime = 0;
    let running = false;
    let prevScore = 0;
    let prevGameOver = false;
    let eventCursor = 0;
    const loop = (ts) => {
        if (!running)
            return;
        const dt = lastTime ? Math.min((ts - lastTime) / 1000, 0.05) : 1 / 60;
        lastTime = ts;
        try {
            engine.step(dt);
        }
        catch (e) {
            console.error('Gargantua:', e);
            running = false;
            return;
        }
        // Poll engine events. onBoot / onBootError also need to see the stream,
        // so the pollers always run when any relevant handler is registered —
        // poll_events_len is cheap enough to peek every frame.
        if (options.onEvent || options.onLogEvent || options.onBoot || options.onBootError) {
            const newLen = engine.poll_events_len();
            if (newLen > eventCursor) {
                try {
                    const events = JSON.parse(engine.poll_events(eventCursor));
                    eventCursor = newLen;
                    for (const ev of events) {
                        options.onEvent?.(ev);
                        if (ev.type === 'log' && options.onLogEvent) {
                            options.onLogEvent(ev);
                        }
                        else if (ev.type === 'bootComplete' && options.onBoot) {
                            options.onBoot();
                        }
                        else if (ev.type === 'bootError' && options.onBootError) {
                            const msg = typeof ev.message === 'string' ? ev.message : 'bundle boot failed';
                            options.onBootError(msg);
                        }
                    }
                }
                catch { /* parse error */ }
            }
        }
        const score = engine.score();
        const gameOver = engine.is_game_over();
        if (score !== prevScore) {
            prevScore = score;
            options.onScore?.(score);
        }
        if (gameOver && !prevGameOver)
            options.onGameOver?.(score);
        prevGameOver = gameOver;
        animFrame = requestAnimationFrame(loop);
    };
    return {
        start() {
            if (!running) {
                running = true;
                lastTime = 0;
                animFrame = requestAnimationFrame(loop);
            }
        },
        stop() {
            running = false;
            cancelAnimationFrame(animFrame);
        },
        restart() {
            engine.restart();
            prevScore = 0;
            prevGameOver = false;
            eventCursor = 0;
        },
        destroy() {
            running = false;
            cancelAnimationFrame(animFrame);
            ac.abort();
            if (audioProc)
                audioProc.disconnect();
            if (audioCtx)
                audioCtx.close();
            for (const h of capabilityHandles)
                engine.release_capability_bridge(h);
            engine.free();
        },
        pause() { engine.pause(); },
        resume() { engine.resume(); },
        callApi(name, args) {
            const argsJson = args !== undefined ? JSON.stringify(args) : undefined;
            return JSON.parse(engine.call_api(name, argsJson));
        },
        listApi() {
            return JSON.parse(engine.list_api());
        },
        capture(width = 0, height = 0) {
            const idx = engine.capture(width, height);
            if (idx < 0)
                return new Uint8Array(0);
            const png = engine.get_capture_png(idx);
            return png;
        },
        sendMessage(name, data) {
            const dataJson = data !== undefined ? JSON.stringify(data) : undefined;
            engine.send_message(name, dataJson);
        },
        setStyleContract(contract) {
            const json = contract === null ? '{}' : JSON.stringify(contract);
            if (styleLocked) {
                // Engine is already style-locked from createGame's pre-boot call;
                // use the live-swap FFI which preserves universe state.
                engine.update_style_contract_json(json);
            }
            else {
                // First contract for this engine — go through the initial-lock
                // path so gg.graphics.setColor/setFont/setLineWidth get nil'd out
                // and style-locked mode activates.
                engine.set_style_contract_json(json);
                styleLocked = true;
            }
        },
        reloadLua(files) {
            engine.reload_lua(files);
        },
        get score() { return engine.score(); },
        get isGameOver() { return engine.is_game_over(); },
        get isPaused() { return engine.is_paused(); },
        get canvas() { return canvas; },
        get virtualWidth() { return currentVw; },
        get virtualHeight() { return currentVh; },
        get engineVersion() { return _wasm.Engine.engine_version(); },
        get engine() { return engine; },
    };
}
/**
 * Fetch a .gg tar bundle from a URL and create a game instance.
 *
 * Combines `fetch()` + `createGame()` into a single call. The browser's
 * HTTP cache (and Cache API if configured) handles caching transparently.
 *
 * @param canvas - The canvas element to render into.
 * @param url - URL of the .gg tar bundle to fetch.
 * @param options - Game options (same as createGame) plus optional fetch config.
 * @returns A Game instance, ready to `.start()`.
 *
 * @example
 * ```ts
 * const game = await createGameFromUrl(canvas, 'https://cdn.example.com/snake.gg');
 * game.start();
 * ```
 */
export async function createGameFromUrl(canvas, url, options = {}) {
    const { fetchOptions, ...gameOptions } = options;
    const resp = await fetch(url, fetchOptions);
    if (!resp.ok) {
        throw new Error(`Failed to fetch bundle from ${url}: ${resp.status} ${resp.statusText}`);
    }
    const bundle = new Uint8Array(await resp.arrayBuffer());
    return createGame(canvas, bundle, gameOptions);
}
/**
 * Fetch a .gg tar bundle from a URL and return the raw bytes.
 *
 * Use this when you need the bundle data for validation, analysis, or
 * custom loading (e.g., with `createGame()` and additional options).
 * The browser's HTTP cache handles caching transparently.
 *
 * @param url - URL of the .gg tar bundle to fetch.
 * @param fetchOptions - Optional RequestInit for the fetch call.
 * @returns The bundle as a Uint8Array.
 */
export async function fetchBundle(url, fetchOptions) {
    const resp = await fetch(url, fetchOptions);
    if (!resp.ok) {
        throw new Error(`Failed to fetch bundle from ${url}: ${resp.status} ${resp.statusText}`);
    }
    return new Uint8Array(await resp.arrayBuffer());
}
// ── Capability bridge helpers ────────────────────────────────
function normalizeCapabilityEntry(entry) {
    if (typeof entry === 'function')
        return { handler: entry };
    return { handler: entry.handler, methods: entry.methods };
}
// eslint-disable-next-line @typescript-eslint/no-explicit-any
function dispatchCapabilityRequest(engine, handleId, requestId, capability, method, argsJson, handler) {
    const respondError = (message) => {
        engine.respond_capability_error(handleId, requestId, message);
    };
    let args;
    try {
        const parsed = JSON.parse(argsJson);
        args = Array.isArray(parsed) ? parsed : [parsed];
    }
    catch (err) {
        respondError(`failed to parse args: ${String(err)}`);
        return;
    }
    const deliver = (response) => {
        switch (response.kind) {
            case 'json':
                engine.respond_capability_json(handleId, requestId, JSON.stringify(response.value ?? null));
                break;
            case 'binary': {
                const bytes = coerceBinary(response.data);
                engine.respond_capability_binary(handleId, requestId, bytes, response.mime ?? null);
                break;
            }
            case 'error':
                respondError(response.message);
                break;
        }
    };
    try {
        const result = handler({ capability, method, args });
        Promise.resolve(result).then((resp) => {
            try {
                deliver(resp);
            }
            catch (err) {
                respondError(`failed to deliver response: ${String(err)}`);
            }
        }, 
        // eslint-disable-next-line @typescript-eslint/no-explicit-any
        (err) => respondError(err?.message ?? String(err)));
    }
    catch (err) {
        // eslint-disable-next-line @typescript-eslint/no-explicit-any
        respondError(err?.message ?? String(err));
    }
}
function coerceBinary(data) {
    if (data instanceof Uint8Array)
        return data;
    if (data instanceof ArrayBuffer)
        return new Uint8Array(data);
    // base64 string — decode via atob (all modern browsers ship it)
    // eslint-disable-next-line no-undef
    const bin = globalThis.atob(data);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++)
        out[i] = bin.charCodeAt(i);
    return out;
}
// ── Tar helper ────────────────────────────────────────────────
function readTarEntry(tar, name) {
    const dec = new TextDecoder();
    let off = 0;
    while (off + 512 <= tar.length) {
        if (tar[off] === 0)
            break;
        let ne = 0;
        while (ne < 100 && tar[off + ne] !== 0)
            ne++;
        const entry = dec.decode(tar.subarray(off, off + ne));
        const size = parseInt(dec.decode(tar.subarray(off + 124, off + 136)).replace(/\0.*/s, '').trim(), 8) || 0;
        const type = tar[off + 156];
        off += 512;
        if (size > 0 && (type === 0x30 || type === 0) && entry === name) {
            return dec.decode(tar.subarray(off, off + size));
        }
        off += Math.ceil(size / 512) * 512;
    }
    return null;
}
function screenToVirtual(canvas, cx, cy, dims) {
    const r = canvas.getBoundingClientRect();
    return { x: (cx - r.left) * dims.vw / r.width, y: (cy - r.top) * dims.vh / r.height };
}
// eslint-disable-next-line @typescript-eslint/no-explicit-any
function setupMouseInput(canvas, engine, dims, resumeAudio, signal) {
    let down = false;
    canvas.addEventListener('mousedown', (e) => {
        if (e.button !== 0)
            return;
        resumeAudio();
        down = true;
        const p = screenToVirtual(canvas, e.clientX, e.clientY, dims);
        engine.touch_start(p.x, p.y);
    }, { signal });
    canvas.addEventListener('mousemove', (e) => {
        const p = screenToVirtual(canvas, e.clientX, e.clientY, dims);
        engine.cursor_move(p.x, p.y);
        if (!down)
            return;
        engine.touch_move(p.x, p.y);
    }, { signal });
    window.addEventListener('mouseup', (e) => {
        if (e.button !== 0 || !down)
            return;
        down = false;
        const p = screenToVirtual(canvas, e.clientX, e.clientY, dims);
        engine.touch_end(p.x, p.y);
    }, { signal });
    canvas.addEventListener('mouseleave', () => {
        engine.cursor_move(-1, -1);
    }, { signal });
}
// eslint-disable-next-line @typescript-eslint/no-explicit-any
function setupTouchInput(canvas, engine, dims, resumeAudio, signal) {
    const swipeStarts = {};
    canvas.addEventListener('touchstart', (e) => {
        e.preventDefault();
        resumeAudio();
        for (const t of Array.from(e.changedTouches)) {
            const p = screenToVirtual(canvas, t.clientX, t.clientY, dims);
            engine.touch_start_id(t.identifier, p.x, p.y);
            swipeStarts[t.identifier] = { x: t.clientX, y: t.clientY, t: Date.now() };
        }
    }, { passive: false, signal });
    canvas.addEventListener('touchmove', (e) => {
        e.preventDefault();
        for (const t of Array.from(e.changedTouches)) {
            const p = screenToVirtual(canvas, t.clientX, t.clientY, dims);
            engine.touch_move_id(t.identifier, p.x, p.y);
        }
    }, { passive: false, signal });
    const onEnd = (e) => {
        e.preventDefault();
        for (const t of Array.from(e.changedTouches)) {
            const p = screenToVirtual(canvas, t.clientX, t.clientY, dims);
            engine.touch_end_id(t.identifier, p.x, p.y);
            const s = swipeStarts[t.identifier];
            if (s) {
                delete swipeStarts[t.identifier];
                const dx = t.clientX - s.x, dy = t.clientY - s.y;
                if (Math.sqrt(dx * dx + dy * dy) > 30 && Date.now() - s.t < 400) {
                    engine.swipe(Math.abs(dx) > Math.abs(dy) ? (dx > 0 ? 'right' : 'left') : (dy > 0 ? 'down' : 'up'));
                }
            }
        }
    };
    canvas.addEventListener('touchend', onEnd, { passive: false, signal });
    canvas.addEventListener('touchcancel', onEnd, { passive: false, signal });
}
// eslint-disable-next-line @typescript-eslint/no-explicit-any
function setupWheelInput(canvas, engine, dims, signal) {
    canvas.addEventListener('wheel', (e) => {
        e.preventDefault();
        const p = screenToVirtual(canvas, e.clientX, e.clientY, dims);
        // Forward raw scroll deltas for gg.input.getScroll()
        engine.scroll_input(-e.deltaX, -e.deltaY);
        // Also drive auto-zoom if camera is configured
        const factor = e.deltaY < 0 ? 1.15 : 1 / 1.15;
        engine.scroll_wheel(factor, p.x, p.y);
    }, { passive: false, signal });
}
// eslint-disable-next-line @typescript-eslint/no-explicit-any
function setupKeyboardInput(engine, vw, vh, hasLeftStick, hasRightStick, buttons, usesSwipe, signal) {
    const keys = {};
    const btnKeys = ['Space', 'ShiftLeft', 'KeyE', 'KeyQ'];
    const moveKeys = ['ArrowUp', 'ArrowDown', 'ArrowLeft', 'ArrowRight', 'KeyW', 'KeyA', 'KeyS', 'KeyD'];
    const updateSticks = () => {
        if (hasLeftStick) {
            let dx = 0, dy = 0;
            if (keys['KeyA'])
                dx--;
            if (keys['KeyD'])
                dx++;
            if (keys['KeyW'])
                dy--;
            if (keys['KeyS'])
                dy++;
            engine.set_stick('left', dx, dy);
        }
        if (hasRightStick) {
            let dx = 0, dy = 0;
            if (keys['ArrowLeft'])
                dx--;
            if (keys['ArrowRight'])
                dx++;
            if (keys['ArrowUp'])
                dy--;
            if (keys['ArrowDown'])
                dy++;
            engine.set_stick('right', dx, dy);
        }
    };
    const swipeMap = {
        ArrowUp: 'up', ArrowDown: 'down', ArrowLeft: 'left', ArrowRight: 'right',
        KeyW: 'up', KeyS: 'down', KeyA: 'left', KeyD: 'right',
    };
    document.addEventListener('keydown', (e) => {
        if (e.repeat)
            return;
        keys[e.code] = true;
        // Swipe games (no sticks)
        if (usesSwipe && !hasLeftStick && swipeMap[e.code]) {
            engine.swipe(swipeMap[e.code]);
            engine.touch_start(vw / 2, vh / 2);
            e.preventDefault();
            return;
        }
        // Tap (space when no buttons)
        if (e.code === 'Space' && buttons.length === 0) {
            engine.touch_start(vw / 2, vh / 2);
            engine.touch_end(vw / 2, vh / 2);
            e.preventDefault();
            return;
        }
        // Button press
        const bi = btnKeys.indexOf(e.code);
        if (bi >= 0 && bi < buttons.length) {
            engine.press_button(buttons[bi].id);
            e.preventDefault();
        }
        updateSticks();
        if (moveKeys.includes(e.code))
            e.preventDefault();
    }, { signal });
    document.addEventListener('keyup', (e) => {
        keys[e.code] = false;
        // Release simulated touch for swipe keys
        if (usesSwipe && !hasLeftStick && swipeMap[e.code]) {
            engine.touch_end(vw / 2, vh / 2);
        }
        // Button release
        const bi = btnKeys.indexOf(e.code);
        if (bi >= 0 && bi < buttons.length)
            engine.release_button(buttons[bi].id);
        updateSticks();
    }, { signal });
}
//# sourceMappingURL=index.js.map