import { Injector, NgZone } from '@angular/core'
import { resolve } from 'path'
import { ConfigService } from 'tabby-core'
import { Frontend } from 'tabby-terminal'
import { bindInput, cellHeight, cellWidth, createViewport } from '../../tabby-terminal/native/viewport.cjs'
import type { NativeAddon, TerminalHandle } from '../../tabby-terminal/native/viewport.cjs'

export function loadNativeAddon (): NativeAddon|undefined {
    if (process.platform !== 'win32' || !process.versions.electron || process.env.TABBY_RUST_TERMINAL !== '1') {
        return undefined
    }
    const path = resolve(process.env.TABBY_RUST_TERMINAL_ADDON ?? 'tabby-terminal/native/target/release/tabby_terminal_native.node')
    try {
        const addon: NativeAddon = window['nodeRequire'](path)
        if (typeof addon.openTerminal === 'function') {
            return addon
        }
        console.warn('Rust terminal addon has no openTerminal export:', path)
    } catch (error) {
        console.warn('Rust terminal addon could not be loaded:', error)
    }
    return undefined
}

export class NativeFrontend extends Frontend {
    private host?: HTMLElement
    private status?: HTMLElement
    private viewport?: ReturnType<typeof createViewport>
    private controls?: ReturnType<typeof bindInput>
    private observer?: ResizeObserver
    private frame?: number
    private terminal?: TerminalHandle
    private columns = 0
    private rows = 0
    private disposed = false
    private zone: NgZone
    private config: ConfigService
    onExit?: () => void

    constructor (injector: Injector, readonly addon: NativeAddon, private paste: () => void) {
        super(injector)
        this.zone = injector.get(NgZone)
        this.config = injector.get(ConfigService)
    }

    async attach (host: HTMLElement): Promise<void> {
        if (this.disposed) {
            return
        }
        this.host = host
        host.dataset.terminalBackend = 'rust'
        this.status = document.createElement('div')
        this.status.setAttribute('role', 'status')
        this.status.style.cssText = 'position:absolute;left:0;bottom:0;z-index:1;white-space:pre-wrap'
        host.append(this.status)
        this.zone.runOutsideAngular(() => {
            this.controls = bindInput(host, text => this.send(text), lines => this.terminal?.scroll(lines), {
                paste: () => this.zone.run(this.paste),
                applicationCursor: () => !!((this.viewport?.modes() ?? 0) & 4),
            })
            this.observer = new ResizeObserver(() => this.fit())
            this.observer.observe(host)
        })
        this.fit()
        this.focus()
        this.ready.next()
        this.ready.complete()
    }

    connect (terminal: TerminalHandle, columns: number, rows: number): void {
        if (this.disposed) {
            terminal.close()
            return
        }
        if (columns !== this.columns || rows !== this.rows) {
            terminal.resize(this.columns, this.rows)
        }
        this.terminal = terminal
        this.zone.runOutsideAngular(() => this.schedulePaint())
    }

    send (text: string): void {
        if (!this.terminal) {
            return
        }
        try {
            if (text.length > 16000) {
                this.showStatus('Terminal paste is limited to 16,000 characters')
            } else {
                const queued = this.terminal.input(text)
                if (queued && this.config.store.terminal.scrollOnInput) {
                    this.scrollToBottom()
                }
                this.showStatus(queued ? '' : 'Terminal input queue is full')
            }
        } catch (error) {
            this.showStatus(error.message)
        }
    }

    showStatus (message: string): void {
        if (this.status) {
            this.status.textContent = message
        }
    }

    private fit (): void {
        if (!this.host?.clientWidth || !this.host.clientHeight) {
            return
        }
        const columns = Math.min(500, Math.max(2, Math.floor(this.host.clientWidth / cellWidth)))
        const rows = Math.min(300, Math.max(1, Math.floor(this.host.clientHeight / cellHeight)))
        if (columns === this.columns && rows === this.rows) {
            return
        }
        try {
            this.terminal?.resize(columns, rows)
        } catch (error) {
            this.showStatus(error.message)
            return
        }
        this.columns = columns
        this.rows = rows
        this.viewport?.destroy()
        this.viewport = createViewport(this.host, columns, rows)
        this.zone.run(() => this.resize.next({ columns, rows }))
    }

    private schedulePaint (): void {
        this.frame = requestAnimationFrame(() => {
            const terminal = this.terminal
            if (!terminal) {
                return
            }
            try {
                const ended = this.viewport?.paint(terminal)
                const alternate = this.isAlternateScreenActive()
                if (alternate !== this.alternateScreenActive.value) {
                    this.zone.run(() => this.alternateScreenActive.next(alternate))
                }
                if (!ended) {
                    this.schedulePaint()
                    return
                }
            } catch (error) {
                this.showStatus(error.message)
            }
            if (this.terminal === terminal) {
                this.terminal = undefined
                terminal.close()
                this.zone.run(() => this.onExit?.())
            }
        })
    }

    destroy (): void {
        this.disposed = true
        if (this.frame !== undefined) {
            cancelAnimationFrame(this.frame)
        }
        this.observer?.disconnect()
        this.controls?.destroy()
        this.viewport?.destroy()
        this.status?.remove()
        if (this.host) {
            delete this.host.dataset.terminalBackend
        }
        this.terminal?.close()
        this.terminal = undefined
        this.onExit = undefined
        super.destroy()
    }

    focus (): void { this.controls?.focus() }
    scrollToTop (): void { this.terminal?.scroll(this.terminal.historySize()) }
    scrollLines (amount: number): void { this.terminal?.scroll(-amount) }
    scrollPages (pages: number): void { this.scrollLines(pages * this.rows) }
    scrollToBottom (): void {
        const offset = this.viewport?.displayOffset()
        if (offset) {
            this.terminal?.scroll(-offset)
        }
    }
    getSelection (): string { return '' }
    copySelection (): void {}
    selectAll (): void {}
    clearSelection (): void {}
    async write (data: string): Promise<void> { this.showStatus(data) }
    clear (): void {}
    visualBell (): void {}
    configure (): void {}
    setZoom (): void {}
    findNext () { return { resultCount: 0 } }
    findPrevious () { return { resultCount: 0 } }
    cancelSearch (): void {}
    saveState (): null { return null }
    restoreState (): void {}
    supportsBracketedPaste (): boolean { return !!((this.viewport?.modes() ?? 0) & 1) }
    isAlternateScreenActive (): boolean { return !!((this.viewport?.modes() ?? 0) & 2) }
}
