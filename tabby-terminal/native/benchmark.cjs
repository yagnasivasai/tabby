const { app, BrowserWindow, ipcMain } = require('electron')
const { join } = require('node:path')

const dependencies = join(__dirname, 'target', 'benchmark', 'node_modules')
const columns = 100
const rows = 28
const history = 25_000
const interactive = process.argv.includes('--interactive')
const latency = process.argv.includes('--latency')
const mode = interactive || process.argv.includes('--native') ? 'native' : 'legacy'
const entry = join(__dirname, '../../scripts/terminal-burst.mjs')
const executable = process.env.TABBY_BENCH_NODE ?? 'node.exe'
const lines = process.env.TABBY_BENCH_LINES ?? '250000'
const marker = '__TABBY_BENCH_END__'
const args = [entry, lines, '--marker']
if (latency) {
    args.push('--latency')
}
let session
let childExited = false

ipcMain.on('benchmark:write', (_event, text) => session?.write(text))
ipcMain.on('benchmark:key', (event, key) => {
    event.sender.sendInputEvent({ type: 'keyDown', keyCode: key })
    event.sender.sendInputEvent({ type: 'char', keyCode: key })
    event.sender.sendInputEvent({ type: 'keyUp', keyCode: key })
})

ipcMain.on('benchmark:start', event => {
    if (mode === 'native') {
        event.returnValue = interactive
            ? { executable: process.env.ComSpec ?? 'cmd.exe', args: ['/d'], cwd: process.cwd() }
            : { executable, args, cwd: process.cwd() }
        return
    }
    const pty = require(join(dependencies, 'node-pty'))
    session = pty.spawn(executable, args, {
        name: 'xterm-256color',
        cols: columns,
        rows,
        cwd: process.cwd(),
        env: process.env,
        useConptyDll: true,
    })
    let pending = 0
    session.onData(data => {
        pending += data.length
        event.sender.send('benchmark:data', data)
        if (pending > 512 * 1024) {
            session.pause()
        }
    })
    session.onExit(() => { childExited = true })
    ipcMain.on('benchmark:ack', (_event, size) => {
        pending -= size
        if (pending < 128 * 1024) {
            session.resume()
        }
    })
    event.returnValue = {}
})

ipcMain.on('benchmark:result', (_event, result) => {
    const processes = app.getAppMetrics().map(({ type, cpu, memory }) => ({ type, cpu, memory }))
    console.log(JSON.stringify({ mode, lines: Number(lines), ...result, processes }))
    // Let the workload finish its final screen update and let Electron close the window.
    setTimeout(() => app.quit(), 500)
})

ipcMain.on('benchmark:error', (_event, error) => {
    console.error(error)
    session?.kill()
    app.exit(1)
})

app.whenReady().then(() => {
    const window = new BrowserWindow({
        width: 1100,
        height: 700,
        webPreferences: {
            nodeIntegration: true,
            contextIsolation: false,
            backgroundThrottling: false,
        },
    })
    const addonPath = process.env.TABBY_BENCH_ADDON
    const config = { dependencies, columns, rows, history, mode, marker, interactive, latency, addonPath }
    window.loadFile(join(__dirname, 'benchmark.html'), { query: { config: JSON.stringify(config) } })
})

app.on('window-all-closed', () => {
    if (session && !childExited) {
        session.kill()
    }
    app.quit()
})
