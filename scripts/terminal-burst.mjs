import { once } from 'node:events'

const lines = Number(process.argv[2] ?? 250_000)
if (!Number.isSafeInteger(lines) || lines < 1) {
    throw new Error('Expected a positive integer line count')
}

const batchSize = 128
const latency = process.argv.includes('--latency')
let echo = '__TABBY_READY__'
if (latency) {
    process.stdin.setRawMode(true)
    process.stdin.on('data', data => {
        const key = data.toString().match(/[a-z]/i)?.[0]?.toLowerCase()
        if (key) {
            echo = `__TABBY_KEY_${key}__`
        }
    })
}

for (let start = 0; start < lines; start += batchSize) {
    let batch = ''
    for (let index = start; index < Math.min(start + batchSize, lines); index++) {
        const probe = latency && index % 8 === 0 ? ` ${echo}` : ''
        batch += `\x1b[32mINFO\x1b[0m record ${index} — 東京 — terminal benchmark${probe}\n`
    }
    if (!process.stdout.write(batch)) {
        await once(process.stdout, 'drain')
    }
    if (latency) {
        await new Promise(resolve => setImmediate(resolve))
    }
}

if (process.argv[3] === '--marker') {
    process.stdout.write('__TABBY_BENCH_END__\n')
    // Give both Windows PTY implementations time to deliver the final screen update.
    await new Promise(resolve => setTimeout(resolve, 250))
}

if (latency) {
    process.stdin.pause()
}
