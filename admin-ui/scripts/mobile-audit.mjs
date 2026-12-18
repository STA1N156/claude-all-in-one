import { spawn } from 'node:child_process'
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import path from 'node:path'

const args = new Set(process.argv.slice(2))
const phase = args.has('--before') ? 'before' : 'after'
const baseUrl = process.env.CAIO_UI_URL ?? 'http://127.0.0.1:5173/admin'
const shotRoot = process.env.CAIO_SHOT_DIR ?? path.resolve('../scratchpad/kimi-caio-ui/shots', phase)
const outputFile = process.env.CAIO_AUDIT_OUTPUT ?? path.resolve(shotRoot, 'audit.json')
const oldRoutes = ['/', '/usage', '/accounts', '/keys', '/groups', '/restock', '/nodes', '/settings', '/logs']
const newRoutes = [
  ...oldRoutes.filter((route) => route !== '/settings'),
  '/settings/general', '/settings/guard', '/settings/workers',
  ...['kiro', 'dario', 'cursor', 'agy', 'codex'].map((id) => `/settings/providers/${id}`),
]
const routes = phase === 'before' ? oldRoutes : newRoutes
const widths = [375, 390, 412, 1440]
const tableRoutes = new Set(['/', '/usage', '/accounts', '/keys', '/logs'])

const profile = await mkdtemp(path.join(tmpdir(), 'caio-mobile-audit-'))
const chrome = spawn('/usr/bin/google-chrome', [
  '--headless=new', '--no-sandbox', '--disable-gpu',
  '--remote-debugging-port=0', `--user-data-dir=${profile}`, 'about:blank',
], { stdio: ['ignore', 'ignore', 'pipe'] })
let stderr = ''
chrome.stderr.on('data', (chunk) => { stderr += chunk.toString() })

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))
async function debuggerUrl() {
  for (let i = 0; i < 100; i++) {
    const match = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/)
    if (match) return match[1]
    await sleep(50)
  }
  throw new Error(`Chrome 未启动: ${stderr}`)
}

class Cdp {
  constructor(url) {
    this.ws = new WebSocket(url)
    this.nextId = 1
    this.pending = new Map()
  }
  async open() {
    await new Promise((resolve, reject) => {
      this.ws.addEventListener('open', resolve, { once: true })
      this.ws.addEventListener('error', reject, { once: true })
    })
    this.ws.addEventListener('message', (event) => {
      const message = JSON.parse(event.data)
      const pending = this.pending.get(message.id)
      if (!pending) return
      this.pending.delete(message.id)
      if (message.error) pending.reject(new Error(JSON.stringify(message.error)))
      else pending.resolve(message.result)
    })
  }
  send(method, params = {}, sessionId) {
    const id = this.nextId++
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject })
      this.ws.send(JSON.stringify({ id, method, params, ...(sessionId ? { sessionId } : {}) }))
    })
  }
  close() { this.ws.close() }
}

let browser
try {
  browser = new Cdp(await debuggerUrl())
  await browser.open()
  const { targetId } = await browser.send('Target.createTarget', { url: 'about:blank' })
  const { sessionId } = await browser.send('Target.attachToTarget', { targetId, flatten: true })
  const send = (method, params) => browser.send(method, params, sessionId)
  await send('Page.enable')
  await send('Runtime.enable')
  await send('Page.addScriptToEvaluateOnNewDocument', {
    source: `sessionStorage.setItem('caioAdminToken', 'mobile-audit-token');
      localStorage.setItem('caioTheme', 'light');
      const style = document.createElement('style');
      style.textContent = '*,*::before,*::after{animation-duration:0s!important;transition-duration:0s!important}';
      document.addEventListener('DOMContentLoaded', () => document.head.appendChild(style), { once: true });`,
  })

  const results = []
  await mkdir(shotRoot, { recursive: true })
  for (const width of widths) {
    await send('Emulation.setDeviceMetricsOverride', {
      width, height: width === 412 ? 780 : width < 768 ? 844 : 900,
      deviceScaleFactor: width === 412 ? 2.6 : 1, mobile: width < 768,
    })
    for (const route of routes) {
      await send('Page.navigate', { url: `${baseUrl}${route === '/' ? '/' : route}` })
      await sleep(1800)
      const expression = `(() => {
        const main = document.querySelector('main');
        const visible = (el, style) => style.display !== 'none' && style.visibility !== 'hidden' && Number(style.opacity) > 0 && el.getClientRects().length > 0;
        const small = [];
        const overflow = [];
        for (const el of document.querySelectorAll('main *')) {
          const style = getComputedStyle(el);
          if (!visible(el, style)) continue;
          const rect = el.getBoundingClientRect();
          const ownText = [...el.childNodes].some((node) => node.nodeType === Node.TEXT_NODE && node.textContent.trim());
          if (ownText && parseFloat(style.fontSize) < 11) small.push({ tag: el.tagName, text: el.textContent.trim().slice(0, 70), size: parseFloat(style.fontSize) });
          if (rect.width > 0 && (rect.right > innerWidth + 1 || rect.left < -1)) {
            let node = el.parentElement;
            let scrollable = false;
            while (node && node !== document.body) {
              const s = getComputedStyle(node);
              if (['auto', 'scroll'].includes(s.overflowX) && node.scrollWidth > node.clientWidth) { scrollable = true; break; }
              node = node.parentElement;
            }
            if (!scrollable) overflow.push({ tag: el.tagName, class: String(el.className).slice(0, 80), text: el.textContent.trim().slice(0, 70), left: Math.round(rect.left), right: Math.round(rect.right) });
          }
        }
        const bottomNavigations = [...document.querySelectorAll('nav')].filter((el) => {
          const style = getComputedStyle(el);
          const rect = el.getBoundingClientRect();
          return visible(el, style) && style.position === 'fixed' && Math.abs(rect.bottom - innerHeight) <= 1 && rect.width >= innerWidth * 0.8;
        });
        return {
          path: location.pathname,
          title: document.querySelector('h1')?.textContent ?? '',
          scrollWidth: main?.scrollWidth ?? document.documentElement.scrollWidth,
          innerWidth,
          horizontalOverflow: (main?.scrollWidth ?? document.documentElement.scrollWidth) > innerWidth,
          smallTextCount: small.length,
          smallText: small.slice(0, 12),
          overflowElementCount: overflow.length,
          overflowElements: overflow.slice(0, 12),
          bottomNavigationCount: bottomNavigations.length,
          cards: document.querySelectorAll('[data-responsive-table="cards"]').length,
          tables: document.querySelectorAll('main table').length,
          carded: document.querySelectorAll('[data-responsive-table="cards"]').length > 0,
        };
      })()`
      const evaluated = await send('Runtime.evaluate', { expression, returnByValue: true })
      if (evaluated.exceptionDetails) throw new Error(JSON.stringify(evaluated.exceptionDetails))
      const audit = evaluated.result.value
      const name = route === '/' ? 'dashboard' : route.slice(1).replaceAll('/', '-')
      const screenshot = await send('Page.captureScreenshot', { format: 'png', fromSurface: true, captureBeyondViewport: false })
      await writeFile(path.join(shotRoot, `${width}-${name}.png`), Buffer.from(screenshot.data, 'base64'))
      results.push({ width, route, ...audit, expectsCards: width < 768 && tableRoutes.has(route) })

      if (phase === 'after' && route === '/accounts' && width === 412) {
        await send('Runtime.evaluate', { expression: `(() => {
          const select = [...document.querySelectorAll('main select')].find((node) => [...node.options].some((option) => option.value === 'agy'));
          if (!select) throw new Error('找不到提供方筛选');
          Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value').set.call(select, 'agy');
          select.dispatchEvent(new Event('change', { bubbles: true }));
        })()` })
        await sleep(700)
        const agyShot = await send('Page.captureScreenshot', { format: 'png', fromSurface: true, captureBeyondViewport: false })
        await writeFile(path.join(shotRoot, '412-accounts-agy.png'), Buffer.from(agyShot.data, 'base64'))
        const compactResult = await send('Runtime.evaluate', { expression: `(() => {
          const first = document.querySelector('[data-account-row]');
          const firstRect = first?.getBoundingClientRect();
          const firstScreenAccountVisible = !!firstRect && firstRect.top >= 0 && firstRect.bottom <= innerHeight;
          document.querySelector('[data-account-list]')?.scrollIntoView({ block: 'start' });
          const rows = [...document.querySelectorAll('[data-account-row]')];
          const rowSeparatorFailures = rows.slice(0, -1).filter((row) => {
            const style = getComputedStyle(row);
            return style.borderBottomStyle === 'none' || parseFloat(style.borderBottomWidth) <= 0;
          }).map((row) => row.dataset.accountRow);
          const lastRowBorderPx = rows.length > 0 ? parseFloat(getComputedStyle(rows[rows.length - 1]).borderBottomWidth) : 0;
          const rowSeparatorsVisible = rows.length > 1 && rowSeparatorFailures.length === 0 && lastRowBorderPx === 0;
          const visibleRows = rows.filter((row) => {
            const rect = row.getBoundingClientRect();
            return rect.top >= 0 && rect.bottom <= innerHeight;
          });
          const headings = [...document.querySelectorAll('[data-mobile-pool-heading]')];
          const quotaColumnFailures = [];
          let quotaColumnChecks = 0;
          let quotaColumnMaxDeltaPx = 0;
          headings.forEach((heading, columnIndex) => {
            const range = document.createRange();
            range.selectNodeContents(heading);
            const headingLeft = range.getBoundingClientRect().left;
            for (const row of rows) {
              const cell = row.querySelectorAll('[data-mobile-pool]')[columnIndex];
              if (!cell) {
                quotaColumnFailures.push({ account: row.dataset.accountRow, column: heading.textContent, error: '缺少额度格' });
                continue;
              }
              const cellLeft = cell.getBoundingClientRect().left;
              const deltaPx = Math.abs(headingLeft - cellLeft);
              quotaColumnChecks += 1;
              quotaColumnMaxDeltaPx = Math.max(quotaColumnMaxDeltaPx, deltaPx);
              if (deltaPx > 2) quotaColumnFailures.push({ account: row.dataset.accountRow, column: heading.textContent, headingLeft, cellLeft, deltaPx });
            }
          });
          return {
            firstScreenAccountVisible,
            compactVisible: visibleRows.length,
            compactRowMaxHeight: Math.max(0, ...rows.filter((row) => row.dataset.expanded !== 'true').map((row) => row.getBoundingClientRect().height)),
            agyRows: rows.length,
            rowSeparatorsVisible,
            rowSeparatorChecks: Math.max(0, rows.length - 1),
            rowSeparatorFailures,
            lastRowBorderPx,
            quotaColumnsAligned: headings.length > 0 && quotaColumnChecks > 0 && quotaColumnFailures.length === 0,
            quotaColumnChecks,
            quotaColumnMaxDeltaPx,
            quotaColumnFailures: quotaColumnFailures.slice(0, 12),
          };
        })()`, returnByValue: true })
        const compactShot = await send('Page.captureScreenshot', { format: 'png', fromSurface: true, captureBeyondViewport: false })
        await writeFile(path.join(shotRoot, '412-accounts-agy-list.png'), Buffer.from(compactShot.data, 'base64'))
        results.push({ width, route: '/accounts/agy-compact', title: 'AGY 紧凑巡检', scrollWidth: width, innerWidth: width,
          horizontalOverflow: false, smallTextCount: 0, overflowElementCount: 0, cards: 0, tables: 0,
          carded: true, expectsCards: false, ...compactResult.result.value })

        await send('Runtime.evaluate', { expression: `document.querySelector('[data-health-filter="cooling"]')?.click()` })
        await sleep(500)
        await send('Runtime.evaluate', { expression: `document.querySelector('[data-account-list]')?.scrollIntoView({ block: 'start' })` })
        const coolingResult = await send('Runtime.evaluate', { expression: `(() => {
          const rows = [...document.querySelectorAll('[data-account-row]')];
          return {
            coolingRows: rows.length,
            shortCoolingBadges: rows.length > 0 && rows.every((row) => row.querySelector('[data-account-status-badge]')?.textContent.trim() === '冷却'),
            coolingReasonsVisible: rows.length > 0 && rows.every((row) => {
              const reason = row.querySelector('[data-account-status-reason]');
              return reason && reason.textContent.trim() !== '' && reason.getBoundingClientRect().height > 0;
            }) && rows.some((row) => row.querySelector('[data-account-status-reason]')?.textContent.includes('恢复')),
          };
        })()`, returnByValue: true })
        const coolingShot = await send('Page.captureScreenshot', { format: 'png', fromSurface: true, captureBeyondViewport: false })
        await writeFile(path.join(shotRoot, '412-accounts-cooling.png'), Buffer.from(coolingShot.data, 'base64'))
        results.push({ width, route: '/accounts/cooling', title: '冷却短状态巡检', scrollWidth: width, innerWidth: width,
          horizontalOverflow: false, smallTextCount: 0, overflowElementCount: 0, cards: 0, tables: 0,
          carded: true, expectsCards: false, ...coolingResult.result.value })
        await send('Runtime.evaluate', { expression: `document.querySelector('[data-health-filter="cooling"]')?.click()` })
        await sleep(300)

        await send('Runtime.evaluate', { expression: `document.querySelector('[data-health-filter="full"]')?.click()` })
        await sleep(500)
        await send('Runtime.evaluate', { expression: `document.querySelector('[data-account-list]')?.scrollIntoView({ block: 'start' })` })
        const fullShot = await send('Page.captureScreenshot', { format: 'png', fromSurface: true, captureBeyondViewport: false })
        await writeFile(path.join(shotRoot, '412-accounts-full-concurrency.png'), Buffer.from(fullShot.data, 'base64'))
        await send('Runtime.evaluate', { expression: `document.querySelector('[data-health-filter="full"]')?.click()` })
        await sleep(300)
        await send('Runtime.evaluate', { expression: `document.querySelector('[data-health-filter="abnormal"]')?.click()` })
        await sleep(500)
        await send('Runtime.evaluate', { expression: `document.querySelector('[data-account-list]')?.scrollIntoView({ block: 'start' })` })
        const abnormalShot = await send('Page.captureScreenshot', { format: 'png', fromSurface: true, captureBeyondViewport: false })
        await writeFile(path.join(shotRoot, '412-accounts-abnormal.png'), Buffer.from(abnormalShot.data, 'base64'))
        await send('Runtime.evaluate', { expression: `document.querySelector('[data-health-filter="abnormal"]')?.click()` })
        await sleep(300)
        await send('Runtime.evaluate', { expression: `document.querySelector('[data-account-row] > button')?.click()` })
        await sleep(300)
        const expandedShot = await send('Page.captureScreenshot', { format: 'png', fromSurface: true, captureBeyondViewport: false })
        await writeFile(path.join(shotRoot, '412-accounts-expanded.png'), Buffer.from(expandedShot.data, 'base64'))

        await send('Runtime.evaluate', { expression: `(() => {
          const select = [...document.querySelectorAll('main select')].find((node) => [...node.options].some((option) => option.value === 'kiro'));
          Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value').set.call(select, 'kiro');
          select.dispatchEvent(new Event('change', { bubbles: true }));
        })()` })
        await sleep(700)
        await send('Runtime.evaluate', { expression: `document.querySelector('[data-account-list]')?.scrollIntoView({ block: 'start' })` })
        const kiroShot = await send('Page.captureScreenshot', { format: 'png', fromSurface: true, captureBeyondViewport: false })
        await writeFile(path.join(shotRoot, '412-accounts-kiro.png'), Buffer.from(kiroShot.data, 'base64'))

        await send('Runtime.evaluate', { expression: `(() => {
          const select = [...document.querySelectorAll('main select')].find((node) => [...node.options].some((option) => option.value === 'codex'));
          Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value').set.call(select, 'codex');
          select.dispatchEvent(new Event('change', { bubbles: true }));
        })()` })
        await sleep(700)
        await send('Runtime.evaluate', { expression: `document.querySelector('[data-account-list]')?.scrollIntoView({ block: 'start' })` })
        const codexShot = await send('Page.captureScreenshot', { format: 'png', fromSurface: true, captureBeyondViewport: false })
        await writeFile(path.join(shotRoot, '412-accounts-codex.png'), Buffer.from(codexShot.data, 'base64'))

        await send('Runtime.evaluate', { expression: `(() => {
          const select = [...document.querySelectorAll('main select')].find((node) => [...node.options].some((option) => option.value === 'agy'));
          Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value').set.call(select, 'agy');
          select.dispatchEvent(new Event('change', { bubbles: true }));
          localStorage.setItem('caioTheme', 'dark');
          document.documentElement.classList.add('dark');
        })()` })
        await sleep(700)
        await send('Runtime.evaluate', { expression: `document.querySelector('[data-account-list]')?.scrollIntoView({ block: 'start' })` })
        const darkShot = await send('Page.captureScreenshot', { format: 'png', fromSurface: true, captureBeyondViewport: false })
        await writeFile(path.join(shotRoot, '412-accounts-agy-dark.png'), Buffer.from(darkShot.data, 'base64'))
        await send('Runtime.evaluate', { expression: `localStorage.setItem('caioTheme', 'light'); document.documentElement.classList.remove('dark')` })
      }

      if (phase === 'after' && route === '/settings/general' && width === 412) {
        await send('Runtime.evaluate', { expression: `document.querySelector('main')?.scrollTo({ top: document.querySelector('main').scrollHeight })` })
        await sleep(500)
        const saveBarResult = await send('Runtime.evaluate', { expression: `(() => {
          const bar = document.querySelector('[data-settings-save-bar]');
          if (!bar) return { saveBarFlush: false, bottomNavigationCount: 0 };
          const rect = bar.getBoundingClientRect();
          return { saveBarFlush: Math.abs(rect.bottom - innerHeight) <= 1, saveBarBottom: rect.bottom, innerHeight, bottomNavigationCount: 0 };
        })()`, returnByValue: true })
        const settingsShot = await send('Page.captureScreenshot', { format: 'png', fromSurface: true, captureBeyondViewport: false })
        await writeFile(path.join(shotRoot, '412-settings-general-bottom.png'), Buffer.from(settingsShot.data, 'base64'))
        results.push({ width, route: '/settings/general/bottom', title: '设置保存栏贴底', scrollWidth: width, innerWidth: width,
          horizontalOverflow: false, smallTextCount: 0, overflowElementCount: 0, cards: 0, tables: 0,
          carded: false, expectsCards: false, ...saveBarResult.result.value })
      }

      if (phase === 'after' && route === '/logs' && width < 768) {
        await send('Runtime.evaluate', { expression: `document.querySelector('[data-responsive-table="cards"] article')?.click()` })
        await sleep(900)
        const modalResult = await send('Runtime.evaluate', { expression: `(() => {
          const dialog = document.querySelector('[role="dialog"]');
          if (!dialog) return { modalFullscreen: false, dialog: null };
          const rect = dialog.getBoundingClientRect();
          return { modalFullscreen: Math.round(rect.width) === innerWidth && Math.round(rect.height) === innerHeight,
            dialog: { width: Math.round(rect.width), height: Math.round(rect.height), innerWidth, innerHeight } };
        })()`, returnByValue: true })
        const modalShot = await send('Page.captureScreenshot', { format: 'png', fromSurface: true, captureBeyondViewport: false })
        await writeFile(path.join(shotRoot, `${width}-logs-detail.png`), Buffer.from(modalShot.data, 'base64'))
        results.push({ width, route: '/logs/detail', title: '请求报文', scrollWidth: width, innerWidth: width,
          horizontalOverflow: false, smallTextCount: 0, overflowElementCount: 0, cards: 0, tables: 0,
          carded: false, expectsCards: false, ...modalResult.result.value })
        await send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Escape', code: 'Escape' })
        await send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'Escape', code: 'Escape' })
        await sleep(250)
      }
    }
  }
  await writeFile(outputFile, JSON.stringify(results, null, 2))
  console.log('宽度\t路由\t标题\tmain 宽\t横溢\t小字\t越界元素\t底栏\t卡片化')
  for (const row of results) {
    console.log(`${row.width}\t${row.route}\t${row.title}\t${row.scrollWidth}\t${row.horizontalOverflow ? '是' : '否'}\t${row.smallTextCount}\t${row.overflowElementCount}\t${row.bottomNavigationCount ?? 0}\t${row.expectsCards ? (row.carded ? '是' : '否') : '—'}`)
  }
  const failed = results.filter((row) => row.horizontalOverflow || row.overflowElementCount > 0 || row.smallTextCount > 0 || (row.expectsCards && !row.carded) || row.modalFullscreen === false || row.saveBarFlush === false || row.quotaColumnsAligned === false || (row.bottomNavigationCount > 0 && row.width < 768) || (row.compactVisible !== undefined && (row.compactVisible < 7 || row.compactRowMaxHeight > 86)) || row.rowSeparatorsVisible === false || row.shortCoolingBadges === false || row.coolingReasonsVisible === false)
  console.log(`\n${results.length} 个场景，${failed.length} 个未通过；截图与明细：${shotRoot}`)
  if (phase === 'after' && failed.length > 0) process.exitCode = 1
} finally {
  if (browser) browser.close()
  chrome.kill('SIGTERM')
  await rm(profile, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 })
}
