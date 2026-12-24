// @vitest-environment happy-dom
import { afterEach, describe, expect, it, vi } from 'vitest'
import { keptPath, pathOf } from './paths'

const shell = (keepFile?: (file: File) => Promise<string>) => {
  vi.stubGlobal('yolren', { pathForFile: () => '', keepFile })
}
afterEach(() => void vi.unstubAllGlobals())

describe('the path of a file the page cannot name', () => {
  it('is that of the copy the shell keeps, kept once', async () => {
    const keepFile = vi.fn(async () => '/data/pasted-files/1-notes.pdf')
    shell(keepFile)
    const file = new File(['x'], 'notes.pdf')
    expect(pathOf(file)).toBeUndefined()
    expect(await keptPath(file)).toBe('/data/pasted-files/1-notes.pdf')
    expect(pathOf(file)).toBe('/data/pasted-files/1-notes.pdf')
  })

  it('is absent when the shell refuses the file or keeps none', async () => {
    shell(() => Promise.reject(new Error('larger than 25 MB')))
    expect(await keptPath(new File(['x'], 'big.bin'))).toBeUndefined()
    shell()
    expect(await keptPath(new File(['x'], 'notes.txt'))).toBeUndefined()
  })
})
