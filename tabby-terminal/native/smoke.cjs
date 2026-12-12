const assert = require('node:assert/strict')
const { join } = require('node:path')
const { setTimeout: delay } = require('node:timers/promises')
const { openTerminal } = require('./target/release/tabby_terminal_native.node')

const header = 6
const cell = 8

function viewport (columns, rows) {
    const stride = columns * cell + 1
    const words = new Uint32Array(header + stride * rows)
    const buffer = Buffer.from(words.buffer)
    const screen = Array.from({ length: rows }, () => '')
    return {
        screen,
        words,
        read (terminal) {
            const changed = terminal.readViewport(buffer)
            for (let row = 0; row < changed; row++) {
                const start = header + row * stride
                const text = []
                for (let column = 0; column < columns; column++) {
                    const offset = start + 1 + cell * column
                    if (!(words[offset + 3] & (64 | 1024))) {
                        text.push(words[offset])
                    }
                }
                screen[words[start]] = String.fromCodePoint(...text).trimEnd()
            }
            return changed
        },
    }
}

async function waitFor (condition, message) {
    const deadline = Date.now() + 15_000
    while (!condition()) {
        assert.ok(Date.now() < deadline, message)
        await delay(10)
    }
}

async function shell () {
    const terminal = await openTerminal(
        process.env.ComSpec ?? 'cmd.exe', ['/d'], process.cwd(), 100, 28, 25000,
        { ...process.env, TABBY_NATIVE_SMOKE: '__PTY_INPUT_OK__' },
    )
    try {
        const initial = viewport(100, 28)
        assert.equal(terminal.input('echo %TABBY_NATIVE_SMOKE%\r'), true)
        await waitFor(() => {
            initial.read(terminal)
            return initial.screen.includes('__PTY_INPUT_OK__')
        }, 'Shell input did not reach ConPTY')
        await waitFor(() => initial.read(terminal) === 0, 'Idle viewport kept emitting unchanged rows')
        terminal.resize(90, 12)
        const resized = viewport(90, 12)
        await waitFor(() => resized.read(terminal) === 12, 'Resize did not invalidate all visible rows')
        assert.equal(terminal.input('exit\r'), true)
        await waitFor(() => {
            resized.read(terminal)
            return resized.words[4] === 1
        }, 'Shell exit did not close the PTY')
    } finally {
        terminal.close()
        terminal.close()
    }
}

async function history () {
    const fixture = join(__dirname, '../../scripts/terminal-burst.mjs')
    const terminal = await openTerminal(process.execPath, [fixture, '80', '--marker'], process.cwd(), 100, 10, 50)
    try {
        const visible = viewport(100, 10)
        await waitFor(() => {
            visible.read(terminal)
            return visible.screen.includes('__TABBY_BENCH_END__')
        }, 'Final burst line missing')
        assert.equal(terminal.historySize(), 50)
        assert.ok(visible.screen.some(line => line.includes('東京')))
        terminal.scroll(50)
        await waitFor(() => {
            visible.read(terminal)
            return visible.words[2] === 50
        }, 'Viewport did not move into scrollback')
        assert.ok(!visible.screen.includes('__TABBY_BENCH_END__'))
    } finally {
        terminal.close()
    }
}

async function main () {
    await shell()
    await history()
    console.log('ConPTY input, idle diffs, resize, exit, Unicode, and bounded scrollback passed.')
}

main().catch(error => {
    console.error(error)
    process.exitCode = 1
})
