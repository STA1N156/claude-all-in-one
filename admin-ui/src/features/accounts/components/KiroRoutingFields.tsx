import { Segment, type SegmentOption } from '@/components/ui/segment'
import { useI18n } from '@/lib/i18n'

const inputClass =
  'w-full rounded-2xl border bg-input px-4 py-2.5 text-sm outline-none transition-colors placeholder:text-muted-foreground'

interface KiroRoutingFieldsProps {
  /** '' = 未指定（号上没写 kiro_endpoint）；其余为显式取值（普通号一律按 responses 处理）。 */
  endpoint: string
  /** 打开弹窗时号上的原值。已不再支持的旧取值（runtime / q / q-rest）按原值决定是否显示，切走了也还能切回来。 */
  originalEndpoint: string
  onEndpointChange: (value: string) => void
  /** FREE 号也派付费模型（opus 等）。 */
  allowPaidModels: boolean
  onAllowPaidModelsChange: (value: boolean) => void
  /** 中档优先目标负载的输入框文本；空串 = 关闭。 */
  preferredLoad: string
  onPreferredLoadChange: (value: string) => void
}

/**
 * Kiro 号专属的三个调度字段：上游端点、FREE 号付费模型开关、中档优先目标负载。
 *
 * 端点只有 1.6.42 的自动分组、Generate、Responses 与「未指定」（老端点 q 已不可写）；号上
 * 已经写了 `runtime` / `q` / `q-rest` 这类残留旧值时，保留原值选项，不让弹窗把现值藏掉。
 * 三个字段都是热改，约 30 秒内经 worker 同步生效，不用重启。
 */
export function KiroRoutingFields({
  endpoint,
  originalEndpoint,
  onEndpointChange,
  allowPaidModels,
  onAllowPaidModelsChange,
  preferredLoad,
  onPreferredLoadChange,
}: KiroRoutingFieldsProps) {
  const { t } = useI18n()

  // responses 排第一：新导入的号默认就走它，选它的人最多。
  // '' 如实标注为「未指定（旧 runtime 协议）」—— 空值在读侧是 Inherit（ksk_ 走旧协议），
  // 不是新端点。
  const endpointOptions: SegmentOption<string>[] = [
    { value: 'responses', label: t('accounts.kiroEndpoint.responses') },
    { value: '', label: t('accounts.kiroEndpoint.default') },
    { value: 'auto', label: t('accounts.kiroEndpoint.auto') },
    { value: 'generate', label: t('accounts.kiroEndpoint.generate') },
  ]
  // 残留旧值（runtime / q / q-rest 等）后端已拒写，但仍要照原值显示出来。
  if (!['', 'auto', 'generate', 'responses'].includes(originalEndpoint)) {
    endpointOptions.push({ value: originalEndpoint, label: originalEndpoint })
  }

  return (
    <>
      <div className="space-y-1.5">
        <span className="text-xs font-medium text-muted-foreground">
          {t('accounts.field.kiroEndpoint')}
        </span>
        <div className="flex flex-wrap items-center gap-2">
          <Segment options={endpointOptions} value={endpoint} onChange={onEndpointChange} />
        </div>
        <p className="text-xs text-muted-foreground">{t('accounts.field.kiroEndpointHint')}</p>
      </div>

      <div className="space-y-1.5">
        <span className="text-xs font-medium text-muted-foreground">
          {t('accounts.field.allowPaidModels')}
        </span>
        <div className="flex flex-wrap items-center gap-2">
          <Segment
            options={[
              { value: 'off', label: t('accounts.queue.off') },
              { value: 'on', label: t('accounts.queue.on') },
            ]}
            value={allowPaidModels ? 'on' : 'off'}
            onChange={(v) => onAllowPaidModelsChange(v === 'on')}
          />
        </div>
        <p className="text-xs text-muted-foreground">{t('accounts.field.allowPaidModelsHint')}</p>
      </div>

      <div className="space-y-1.5">
        <label
          htmlFor="edit-account-preferred-load"
          className="text-xs font-medium text-muted-foreground"
        >
          {t('accounts.field.preferredLoad')}
        </label>
        {/* 用文本框 + decimal 键盘而不是 type=number:number 框遇到 "1,5" 这类非法输入
            会把值变成空串(= 关闭),还会因 step/max 拦住整张表单的保存。 */}
        <input
          id="edit-account-preferred-load"
          type="text"
          inputMode="decimal"
          autoComplete="off"
          value={preferredLoad}
          onChange={(event) => onPreferredLoadChange(event.target.value)}
          placeholder={t('accounts.field.preferredLoadPlaceholder')}
          className={inputClass}
        />
        <p className="text-xs text-muted-foreground">{t('accounts.field.preferredLoadHint')}</p>
      </div>
    </>
  )
}
