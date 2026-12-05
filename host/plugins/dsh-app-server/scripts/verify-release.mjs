import { open } from 'node:fs/promises'

for (const [arch, machine] of [['x64', 0x8664], ['arm64', 0xaa64]]) {
  const path = new URL(`../bin/win32-${arch}/dsh-app-server-pipe.exe`, import.meta.url)
  const executable = await open(path, 'r')
  try {
    const dos = Buffer.alloc(64)
    const pe = Buffer.alloc(6)
    if ((await executable.read(dos)).bytesRead !== dos.length || dos.toString('ascii', 0, 2) !== 'MZ'
        || (await executable.read(pe, 0, pe.length, dos.readUInt32LE(60))).bytesRead !== pe.length
        || pe.readUInt32LE(0) !== 0x4550 || pe.readUInt16LE(4) !== machine) {
      throw new Error(`The release requires a Windows ${arch} App Server pipe executable`)
    }
  } finally {
    await executable.close()
  }
}
