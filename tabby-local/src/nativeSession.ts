import { Injector } from '@angular/core'
import { SessionOptions } from './api'
import { NativeFrontend } from './nativeFrontend'
import { Session } from './session'
import type { TerminalHandle } from '../../tabby-terminal/native/viewport.cjs'

export class NativeSession extends Session {
    private terminal?: TerminalHandle
    private aborted = false
    private cwd: string|null = null

    constructor (injector: Injector, private frontend: NativeFrontend, private history: number) {
        super(injector)
    }

    async start (options: SessionOptions): Promise<void> {
        const { args, ptyOptions } = this.getLaunchOptions(options)
        this.cwd = ptyOptions.cwd ?? process.cwd()
        try {
            const terminal = await this.frontend.addon.openTerminal(
                options.command, args, this.cwd, ptyOptions.cols, ptyOptions.rows,
                this.history, ptyOptions.env,
            )
            if (this.aborted) {
                terminal.close()
                return
            }
            this.terminal = terminal
            this.frontend.onExit = () => { void this.destroy() }
            this.frontend.connect(terminal, ptyOptions.cols, ptyOptions.rows)
            this.open = true
        } catch (error) {
            this.kill()
            this.frontend.showStatus(`Could not start ${options.command}: ${error.message}`)
        }
    }

    resize (): void {}
    write (data: Buffer): void { this.frontend.send(data.toString()) }
    kill (): void {
        this.aborted = true
        this.terminal?.close()
        this.terminal = undefined
    }
    async destroy (): Promise<void> {
        this.kill()
        await super.destroy()
    }
    async gracefullyKillProcess (): Promise<void> { this.kill() }
    supportsWorkingDirectory (): boolean { return !!this.cwd }
    async getWorkingDirectory (): Promise<string|null> { return this.cwd }
}
