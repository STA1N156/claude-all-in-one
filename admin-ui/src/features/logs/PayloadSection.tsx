import { useState, type ReactNode } from 'react'
import { Download } from 'lucide-react'

import { Button } from '@/components/ui/button'
import { ErrorNote } from '@/components/ui/error-note'
import { Skeleton } from '@/components/ui/skeleton'
import { useI18n } from '@/lib/i18n'

import { fetchLogPayload } from './api'
import { clientErrorMessage } from './errorKind'
import { useLogPayload } from './hooks'
import { PayloadView, type PayloadMode } from './PayloadView'
import type { LogBlob, LogPayloadKind, LogPayloadSize } from './types'

/** 超过此体积的报文不自动拉取,点「加载」才取(防一打开详情就拉下数 MB 并在主线程解析)。 */
export const AUTO_LOAD_PAYLOAD_BYTES = 512 * 1024

export function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`
  return `${(n / 1024 / 1024).toFixed(1)} MB`
}

/** 把完整报文文本下载为本地文件(大报文不便在弹窗里看时用)。 */
function downloadText(filename: string, content: string): void {
  const blob = new Blob([content], { type: 'application/json' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = filename
  a.click()
  URL.revokeObjectURL(url)
}

interface PayloadSectionProps {
  logId: number
  kind: LogPayloadKind
  size: LogPayloadSize
  mode: PayloadMode
  blobs: LogBlob[]
  /** 兼容旧后端:详情响应直接携带的内联正文;有值时不再请求 `/payload/{kind}`。 */
  inlineText?: string
  /** 标题(可按已取到的正文变,如回复是错误体时);未取到时入参 undefined。 */
  title: (text: string | undefined) => string
}

/** 一份报文:小报文自动取,大报文先显示体积、点击再取;下载不必先渲染。 */
export function PayloadSection({ logId, kind, size, mode, blobs, inlineText, title }: PayloadSectionProps) {
  const { t } = useI18n()
  const empty = size.bytes === 0
  const hasInline = inlineText !== undefined
  const [requested, setRequested] = useState(size.bytes <= AUTO_LOAD_PAYLOAD_BYTES)
  const [downloading, setDownloading] = useState(false)
  const [downloadError, setDownloadError] = useState<unknown>(null)
  const { data, isPending, isError, error, refetch } = useLogPayload(
    logId,
    kind,
    requested && !empty && !hasInline,
  )
  const availableText = empty ? '' : hasInline ? inlineText : data
  const text = empty || requested ? availableText : undefined

  const download = async () => {
    setDownloadError(null)
    setDownloading(true)
    try {
      const content = availableText ?? (await fetchLogPayload(logId, kind))
      downloadText(`${kind}-${logId}.json`, content)
    } catch (err) {
      setDownloadError(err)
    } finally {
      setDownloading(false)
    }
  }

  let body: ReactNode
  if (text !== undefined) {
    body = <PayloadView raw={text} mode={mode} logId={logId} blobs={blobs} />
  } else if (!requested) {
    body = (
      <Button variant="outline" size="sm" onClick={() => setRequested(true)}>
        {t('logs.detail.loadPayload', { size: formatBytes(size.bytes) })}
      </Button>
    )
  } else if (isError) {
    body = (
      <div className="space-y-2">
        <ErrorNote error={error} />
        <Button variant="outline" size="sm" onClick={() => void refetch()}>
          {t('logs.detail.retryPayload')}
        </Button>
      </div>
    )
  } else if (isPending) {
    body = <Skeleton className="h-48 w-full" />
  }

  return (
    <div>
      <div className="mb-1.5 flex items-center justify-between">
        <p className="text-xs font-semibold text-muted-foreground">
          {title(text)}
          <span className="ml-1.5 font-normal">{formatBytes(size.bytes)}</span>
        </p>
        <button
          type="button"
          disabled={downloading}
          onClick={() => void download()}
          className="inline-flex items-center gap-1 rounded-lg px-2 py-1 text-xs text-muted-foreground hover:bg-black/5 disabled:opacity-50 dark:hover:bg-white/5"
        >
          <Download className="h-3 w-3" />
          {t('logs.detail.download')}
        </button>
      </div>
      {downloadError ? (
        <div className="mb-2">
          <ErrorNote error={downloadError} />
        </div>
      ) : null}
      {body}
    </div>
  )
}

/** 分类器拦截横幅:取回复体里客户实收的错误文案(与回复区共用同一缓存,同样遵守大报文按需加载门槛)。 */
export function ClassifierBanner({
  logId,
  responseBytes,
  inlineText,
}: {
  logId: number
  responseBytes: number
  inlineText?: string
}) {
  const { t } = useI18n()
  const autoLoad = inlineText === undefined && responseBytes > 0 && responseBytes <= AUTO_LOAD_PAYLOAD_BYTES
  const { data: fetchedData, isPending, isError, error, refetch } = useLogPayload(logId, 'response', autoLoad)
  const data = inlineText ?? fetchedData

  let detail: ReactNode
  if (responseBytes === 0) {
    detail = (
      <p className="mt-1 whitespace-pre-wrap break-words text-xs text-rose-700/90 dark:text-rose-200/90">
        {t('logs.detail.classifierMidStream')}
      </p>
    )
  } else if (data !== undefined) {
    detail = (
      <p className="mt-1 whitespace-pre-wrap break-words text-xs text-rose-700/90 dark:text-rose-200/90">
        {clientErrorMessage(data) ?? t('logs.detail.classifierMidStream')}
      </p>
    )
  } else if (isError) {
    detail = (
      <div className="mt-2 space-y-1.5">
        <ErrorNote error={error} />
        <Button variant="outline" size="sm" onClick={() => void refetch()}>
          {t('logs.detail.retryPayload')}
        </Button>
      </div>
    )
  } else if (autoLoad && isPending) {
    detail = (
      <p className="mt-1 text-xs text-rose-700/80 dark:text-rose-200/80">
        {t('logs.detail.loadingPayload')}
      </p>
    )
  } else {
    detail = (
      <p className="mt-1 whitespace-pre-wrap break-words text-xs text-rose-700/90 dark:text-rose-200/90">
        {t('logs.detail.classifierLargeResponse', { size: formatBytes(responseBytes) })}
      </p>
    )
  }

  return (
    <div className="rounded-2xl border border-rose-300 bg-rose-50 px-4 py-3 dark:border-rose-400/30 dark:bg-rose-500/10">
      <p className="text-sm font-semibold text-rose-700 dark:text-rose-300">
        {t('logs.detail.classifierBlocked')}
      </p>
      {detail}
    </div>
  )
}
