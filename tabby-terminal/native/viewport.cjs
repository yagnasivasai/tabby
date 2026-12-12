const headerWords = 6
const cellWords = 8
const cellWidth = 9
const cellHeight = 18
const paletteCache = new Map()

function cssColor (rgb) {
    if (!paletteCache.has(rgb)) {
        if (paletteCache.size === 1024) {
            paletteCache.clear()
        }
        paletteCache.set(rgb, '#' + rgb.toString(16).padStart(6, '0'))
    }
    return paletteCache.get(rgb)
}

function createViewport (host, columns, rows, onRow) {
    const canvas = document.createElement('canvas')
    const cursor = document.createElement('div')
    host.style.position = 'relative'
    const context = canvas.getContext('2d', { alpha: false })
    const rowWords = 1 + columns * cellWords
    const words = new Uint32Array(headerWords + rows * rowWords)
    const destination = Buffer.from(words.buffer)
    const density = window.devicePixelRatio
    canvas.width = Math.round(columns * cellWidth * density)
    canvas.height = Math.round(rows * cellHeight * density)
    canvas.style.width = columns * cellWidth + 'px'
    canvas.style.height = rows * cellHeight + 'px'
    context.scale(density, density)
    context.textBaseline = 'top'
    cursor.style.cssText = 'position:absolute;top:0;left:0;pointer-events:none;border:1px solid #ddd;box-sizing:border-box;display:none'
    cursor.style.width = cellWidth + 'px'
    cursor.style.height = cellHeight + 'px'
    host.append(canvas, cursor)
    let dirtyRows = 0
    let skippedPolls = 0
    let currentFont
    const canBatchText = typeof context.letterSpacing === 'string'
    const fontWidths = new Map()

    function drawText (text, x, y, width, flags, color, asciiRun = false) {
        const font = `${flags & 4 ? 'italic ' : ''}${flags & 2 ? 'bold ' : ''}14px Consolas, monospace`
        if (currentFont !== font) {
            context.font = font
            currentFont = font
        }
        context.fillStyle = cssColor(color)
        if (canBatchText) {
            context.letterSpacing = '0px'
            if (asciiRun) {
                if (!fontWidths.has(font)) {
                    fontWidths.set(font, context.measureText('M').width)
                }
                context.letterSpacing = `${cellWidth - fontWidths.get(font)}px`
            }
        }
        context.fillText(text, x, y + 1, width)
    }

    function paint (terminal) {
        const count = terminal.readViewport(destination)
        if (count < 0) {
            skippedPolls++
            return false
        }
        dirtyRows += count
        cursor.style.display = words[0] === 0xffffffff ? 'none' : 'block'
        if (words[0] !== 0xffffffff) {
            cursor.style.transform = `translate(${words[1] * cellWidth}px, ${words[0] * cellHeight}px)`
        }
        for (let row = 0; row < count; row++) {
            const base = headerWords + row * rowWords
            const y = words[base] * cellHeight
            let text = ''
            for (let start = 0; start < columns;) {
                const color = words[base + 3 + start * cellWords]
                let end = start + 1
                while (end < columns && words[base + 3 + end * cellWords] === color) {
                    end++
                }
                context.fillStyle = cssColor(color)
                context.fillRect(start * cellWidth, y, (end - start) * cellWidth, cellHeight)
                start = end
            }
            for (let column = 0; column < columns;) {
                const offset = base + 1 + column * cellWords
                const codepoint = words[offset]
                const flags = words[offset + 3]
                const x = column * cellWidth
                const wide = flags & 32
                column++
                if (flags & (64 | 1024)) {
                    continue
                }
                let character = String.fromCodePoint(codepoint)
                for (let index = 4; index < 8 && words[offset + index]; index++) {
                    character += String.fromCodePoint(words[offset + index])
                }
                const fg = words[offset + 1]
                if (canBatchText && codepoint >= 33 && codepoint <= 126 && character.length === 1 && !(flags & (32 | 256))) {
                    while (column < columns) {
                        const next = base + 1 + column * cellWords
                        const nextCodepoint = words[next]
                        if (nextCodepoint < 32 || nextCodepoint > 126 || words[next + 4] ||
                            words[next + 1] !== fg || words[next + 3] !== flags) {
                            break
                        }
                        character += String.fromCharCode(nextCodepoint)
                        column++
                    }
                    drawText(character.trimEnd(), x, y, cellWidth * character.length, flags, fg, true)
                } else if (codepoint !== 32 && !(flags & 256)) {
                    drawText(character, x, y, cellWidth * (wide ? 2 : 1), flags, fg)
                }
                if (onRow) {
                    text += character
                }
            }
            onRow?.(words[base], text.trimEnd())
        }
        return (words[4] & 1) !== 0
    }

    return {
        paint,
        modes: () => words[4] >>> 1,
        displayOffset: () => words[2],
        destroy () {
            canvas.remove()
            cursor.remove()
        },
        metrics () {
            return {
                viewportRows: dirtyRows,
                viewportBytes: dirtyRows * rowWords * 4,
                skippedPolls,
                historyRows: words[3],
            }
        },
    }
}

const specialKeys = {
    Enter: '\r', Backspace: '\x7f', Tab: '\t', Escape: '\x1b',
    ArrowUp: '\x1b[A', ArrowDown: '\x1b[B', ArrowRight: '\x1b[C', ArrowLeft: '\x1b[D',
    Home: '\x1b[H', End: '\x1b[F', Delete: '\x1b[3~', Insert: '\x1b[2~',
    PageUp: '\x1b[5~', PageDown: '\x1b[6~',
}

function bindInput (host, write, scroll, options = {}) {
    const input = document.createElement('textarea')
    input.setAttribute('aria-label', 'Terminal input')
    input.spellcheck = false
    input.style.cssText = 'position:absolute;top:0;left:0;width:1px;height:1px;opacity:0;pointer-events:none'
    host.append(input)
    const focus = () => input.focus({ preventScroll: true })
    const scrollWheel = event => {
        scroll(Math.sign(-event.deltaY) * 3)
        event.preventDefault()
    }
    host.addEventListener('mousedown', focus)
    host.addEventListener('wheel', scrollWheel, { passive: false })
    input.addEventListener('keydown', event => {
        if (event.defaultPrevented || event.isComposing || event.metaKey || event.altKey) {
            return
        }
        const key = event.key
        let text = event.ctrlKey
            ? (/^[a-z]$/i.test(key) && !event.shiftKey && key.toLowerCase() !== 'v'
                    ? String.fromCharCode(key.toUpperCase().charCodeAt(0) - 64) : null)
            : specialKeys[key] ?? (key.length === 1 ? key : null)
        if (text) {
            if (options.applicationCursor?.() && /^(Arrow|Home|End)/.test(key)) {
                text = text.replace('\x1b[', '\x1bO')
            }
            event.preventDefault()
            write(text)
        }
    })
    input.addEventListener('paste', event => {
        if (options.paste) {
            event.preventDefault()
            options.paste()
        }
    })
    input.addEventListener('input', event => {
        if (!event.isComposing && input.value) {
            const text = input.value.replace(/\r?\n/g, '\r')
            input.value = ''
            write(text)
        }
    })
    return {
        focus,
        destroy () {
            host.removeEventListener('mousedown', focus)
            host.removeEventListener('wheel', scrollWheel)
            input.remove()
        },
    }
}

module.exports = { createViewport, bindInput, cellWidth, cellHeight }

