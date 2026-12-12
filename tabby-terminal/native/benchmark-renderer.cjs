const { ipcRenderer } = require('electron')
const { join } = require('node:path')
const config = JSON.parse(new URLSearchParams(location.search).get('config'))
const { dependencies, columns, rows, history, mode, marker, interactive, latency, addonPath } = config
const host = document.querySelector('#terminal')
const intervals = []
let begin
let previousFrame
let finished = false
let messages = 0
let rawIpcBytes = 0
let renderer = 'Canvas 2D'
let pending
let sends = 0
let timer
const samples = []

function requestProbe () {
    if (!finished && !pending && timer === undefined) {
        timer = setTimeout(() => {
            timer = undefined
            if (!finished) {
                const key = String.fromCharCode(97 + sends++ % 26)
                pending = { key }
                ipcRenderer.send('benchmark:key', key)
            }
        }, 40)
    }
}

window.addEventListener('keydown', event => {
    if (pending?.key === event.key.toLowerCase() && pending.time === undefined) {
        pending.time = performance.now()
    }
}, true)

function observeProbe (text) {
    if (text?.endsWith('__TABBY_READY__')) {
        requestProbe()
    } else if (pending?.time !== undefined && text?.endsWith(`__TABBY_KEY_${pending.key}__`) && !pending.observed) {
        const probe = pending
        probe.observed = true
        requestAnimationFrame(() => {
            samples.push(performance.now() - probe.time)
            pending = undefined
            requestProbe()
        })
    }
}

function percentile (sorted, rank) {
    return sorted[Math.ceil(sorted.length * rank) - 1] ?? null
}

function report () {
    finished = true
    const elapsedMilliseconds = performance.now() - begin
    intervals.sort((left, right) => left - right)
    samples.sort((left, right) => left - right)
    ipcRenderer.send('benchmark:result', {
        renderer,
        elapsedMilliseconds,
        frames: intervals.length,
        p95FrameMilliseconds: percentile(intervals, 0.95),
        framesOver25Milliseconds: intervals.filter(interval => interval > 25).length,
        messages,
        rawIpcBytes,
        rendererHeapBytes: require('node:v8').getHeapStatistics().used_heap_size,
        ...(latency ? {
            probesSent: sends,
            probesDisplayed: samples.length,
            p50InputMilliseconds: percentile(samples, 0.50),
            p95InputMilliseconds: percentile(samples, 0.95),
            inputSamplesMilliseconds: samples,
        } : {}),
        ...paint.metrics?.(),
    })
}

function frame (timestamp) {
    if (previousFrame !== undefined) {
        intervals.push(timestamp - previousFrame)
    }
    previousFrame = timestamp
    if (paint()) {
        if (!finished) {
            // Include the observation callback for a probe drawn in the last frame.
            finished = true
            requestAnimationFrame(report)
        }
    }
    if (!finished) {
        requestAnimationFrame(frame)
    }
}

function legacy () {
    const { Terminal } = require(join(dependencies, '@xterm/xterm'))
    const { WebglAddon } = require(join(dependencies, '@xterm/addon-webgl'))
    const css = document.createElement('link')
    css.rel = 'stylesheet'
    css.href = require('node:url').pathToFileURL(join(dependencies, '@xterm/xterm/css/xterm.css')).href
    document.head.append(css)
    const terminal = new Terminal({ cols: columns, rows, scrollback: history, fontFamily: 'Consolas' })
    terminal.open(host)
    terminal.focus()
    terminal.onData(text => ipcRenderer.send('benchmark:write', text))
    renderer = 'xterm DOM'
    try {
        terminal.loadAddon(new WebglAddon())
        renderer = 'xterm WebGL'
    } catch {}
    window.addEventListener('pagehide', () => terminal.dispose(), { once: true })
    if (latency) {
        terminal.onRender(({ start, end }) => {
            const buffer = terminal.buffer.active
            for (let row = start; row <= end; row++) {
                observeProbe(buffer.getLine(buffer.viewportY + row)?.translateToString(true))
            }
        })
    }
    let done = false
    ipcRenderer.on('benchmark:data', (_event, data) => {
        messages++
        rawIpcBytes += Buffer.byteLength(data)
        terminal.write(data, () => {
            ipcRenderer.send('benchmark:ack', data.length)
            const buffer = terminal.buffer.active
            for (let row = buffer.cursorY; !done && row >= Math.max(0, buffer.cursorY - 2); row--) {
                done = buffer.getLine(buffer.baseY + row)?.translateToString(true) === marker
            }
        })
    })
    return () => done
}

function native () {
    const { createViewport, bindInput } = require('./viewport.cjs')
    const { openTerminal } = require(addonPath ?? './target/release/tabby_terminal_native.node')
    let terminal
    let done = false
    let viewportMilliseconds = 0
    const viewport = createViewport(host, columns, rows, interactive ? undefined : (_row, text) => {
        done ||= text === marker
        if (latency) {
            observeProbe(text)
        }
    })
    const controls = bindInput(host, text => terminal?.input(text), lines => terminal?.scroll(lines))
    controls.focus()
    window.addEventListener('pagehide', () => {
        terminal?.close()
        controls.destroy()
        viewport.destroy()
    }, { once: true })
    const paintNative = () => {
        if (terminal) {
            const start = performance.now()
            viewport.paint(terminal)
            viewportMilliseconds += performance.now() - start
        }
        return done
    }
    paintNative.start = async options => {
        terminal = await openTerminal(options.executable, options.args, options.cwd, columns, rows, history)
    }
    paintNative.metrics = () => ({ ...viewport.metrics(), ...terminal?.diagnostics?.(), viewportMilliseconds })
    return paintNative
}

let paint
try {
    paint = mode === 'legacy' ? legacy() : native()
    requestAnimationFrame(timestamp => {
        begin = performance.now()
        previousFrame = timestamp
        const options = ipcRenderer.sendSync('benchmark:start')
        paint.start?.(options).catch(error => ipcRenderer.send('benchmark:error', error.stack))
        requestAnimationFrame(frame)
    })
    if (!interactive) {
        setTimeout(() => {
            if (!finished) {
                ipcRenderer.send('benchmark:error', 'Terminal benchmark timed out waiting for the output marker')
            }
        }, 120_000)
    }
} catch (error) {
    ipcRenderer.send('benchmark:error', error.stack)
}
