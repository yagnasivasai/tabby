const assert = require('node:assert/strict')
const { resolve } = require('node:path')
const { performance } = require('node:perf_hooks')

const addon = require(resolve(process.argv.at(-1)))
const size = 80 * 24 * 16
const samples = 1_000

for (const [label, backing, fill] of [
    ['Buffer', Buffer.alloc(size + 2), addon.fillBuffer],
    ['Uint8Array', new Uint8Array(size + 2), addon.fillUint8Array],
]) {
    const viewport = backing.subarray(1, size + 1)
    fill(viewport, 0xa5)
    assert.equal(backing[0], 0)
    assert.equal(backing[size + 1], 0)
    assert.ok(viewport.every(byte => byte === 0xa5))

    const timings = []
    for (let index = 0; index < samples; index++) {
        const start = performance.now()
        fill(viewport, index % 256)
        timings.push(performance.now() - start)
    }
    timings.sort((left, right) => left - right)
    console.log(JSON.stringify({
        runtime: process.versions.electron ? 'electron' : 'node',
        type: label,
        bytes: viewport.length,
        samples,
        p50Milliseconds: timings[Math.ceil(samples * 0.50) - 1],
        p95Milliseconds: timings[Math.ceil(samples * 0.95) - 1],
    }))
}
