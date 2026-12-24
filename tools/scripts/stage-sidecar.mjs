/**
 * Stages what an installed Egoista carries next to its executable, in src-tauri/resources:
 *   node(.exe)   the Node that is running this script (the server needs `node:sqlite`, Node >= 22.18)
 *   server/      apps/server with its production dependencies as plain files (no symlinks, so the
 *                installer can copy it on every OS), built from the workspace as it is now.
 * Run it after `pnpm install`, on the OS the installer is built for: node-pty and the keyring
 * ship native code per platform. src-tauri/tauri.bundle.conf.json then lists the folder as
 * resources, and src-tauri/src/server_supervisor.rs starts that pair.
 */
import { spawnSync } from 'node:child_process'
import {
  chmodSync,
  copyFileSync,
  cpSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  rmSync,
  statSync,
} from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')
const out = path.join(root, 'src-tauri', 'resources')
const windows = process.platform === 'win32'

function pnpm(args, extraEnv = {}) {
  const run = spawnSync('pnpm', args, {
    cwd: root,
    stdio: 'inherit',
    shell: windows,
    // pnpm 11 checks node_modules against the lockfile before every run and offers to rebuild them;
    // that must never happen from this script.
    env: {
      ...process.env,
      npm_config_verify_deps_before_run: 'false',
      pnpm_config_verify_deps_before_run: 'false',
      ...extraEnv,
    },
  })
  if (run.status !== 0) throw new Error(`pnpm ${args.join(' ')} failed (${run.status})`)
}

/** Deletes files under `dir` whose names match, and returns how many. */
function sweep(dir, matches) {
  let removed = 0
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name)
    if (entry.isSymbolicLink()) {
      rmSync(full, { force: true, recursive: true })
      removed += 1
    } else if (entry.isDirectory()) {
      if (matches(entry.name, true)) {
        rmSync(full, { recursive: true, force: true })
        removed += 1
      } else removed += sweep(full, matches)
    } else if (matches(entry.name, false)) {
      rmSync(full, { force: true })
      removed += 1
    }
  }
  return removed
}

rmSync(out, { recursive: true, force: true })
mkdirSync(out, { recursive: true })

console.log('building the server and what it imports')
pnpm(['--filter', '@harness/server', 'build'])

console.log('deploying the server with its production dependencies')
// Deployed outside the workspace (inside it pnpm links the workspace packages instead of
// copying them), then copied in with every link followed.
const deployed = path.join(mkdtempSync(path.join(tmpdir(), 'egoista-server-')), 'server')
// `hoisted`: one flat node_modules of real files (the default layout is symlinks into .pnpm).
pnpm([
  '--config.node-linker=hoisted',
  '--filter',
  '@harness/server',
  '--prod',
  '--legacy',
  'deploy',
  deployed,
])
cpSync(deployed, path.join(out, 'server'), { recursive: true, dereference: true })
rmSync(path.dirname(deployed), { recursive: true, force: true })

const server = path.join(out, 'server')
const modules = path.join(server, 'node_modules')
for (const leftover of ['.bin', '.modules.yaml', '.package-map.json', '.pnpm']) {
  rmSync(path.join(modules, leftover), { recursive: true, force: true })
}
// node-pty keeps a prebuilt binding per platform; only this one is needed.
const prebuilds = path.join(modules, 'node-pty', 'prebuilds')
if (existsSync(prebuilds)) {
  const mine = `${process.platform}-${process.arch}`
  for (const name of readdirSync(prebuilds)) {
    if (name !== mine) rmSync(path.join(prebuilds, name), { recursive: true, force: true })
  }
}
// The workspace's own packages run from dist/; their sources and tests stay home.
const own = path.join(modules, '@harness')
for (const folder of [server, ...readdirSync(own).map((name) => path.join(own, name))]) {
  for (const extra of ['src', 'tsconfig.json', 'tsconfig.tsbuildinfo'])
    rmSync(path.join(folder, extra), { recursive: true, force: true })
}
const removed = sweep(
  server,
  (name, isDir) => (!isDir && /\.(map|d\.[cm]?ts)$/.test(name)) || (isDir && name === 'test'),
)
console.log(`removed ${removed} files that are not needed at run time`)

const node = path.join(out, windows ? 'node.exe' : 'node')
copyFileSync(process.execPath, node)
if (!windows) chmodSync(node, 0o755)

const size = (dir) =>
  readdirSync(dir, { withFileTypes: true }).reduce(
    (sum, e) =>
      sum +
      (e.isDirectory() ? size(path.join(dir, e.name)) : statSync(path.join(dir, e.name)).size),
    0,
  )
console.log(`staged ${path.relative(root, out)}: ${(size(out) / 1048576).toFixed(0)} MB`)
