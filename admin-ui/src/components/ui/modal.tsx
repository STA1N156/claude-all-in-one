import { useEffect, type ReactNode } from 'react'
import { AnimatePresence, motion } from 'framer-motion'
import { X } from 'lucide-react'

import { Card } from '@/components/ui/card'
import { useI18n } from '@/lib/i18n'
import { cn } from '@/lib/utils'

interface ModalProps {
  open: boolean
  onClose: () => void
  title: string
  children: ReactNode
  /** 外层容器附加样式。桌面宽度要写 `md:max-w-*`(默认 md:max-w-md;不带 md: 前缀会被默认值压住)。 */
  className?: string
  /** 可选右侧扩展面板（如代理池管理浏览面板）：桌面端在主弹窗右侧并排展开，窄屏全屏覆盖。 */
  sidePanel?: ReactNode
  /** 按 Esc 时若存在侧边面板，优先收起侧边面板而非关闭整个弹窗。 */
  onCloseSidePanel?: () => void
}

/** 通用对话框：统一遮罩点击 / Esc 关闭、标题栏与进出场动画。 */
export function Modal({
  open,
  onClose,
  title,
  children,
  className,
  sidePanel,
  onCloseSidePanel,
}: ModalProps) {
  const { t } = useI18n()
  const hasSidePanel = Boolean(sidePanel)

  // Esc 关闭（有侧边面板时优先收起侧边面板）
  useEffect(() => {
    if (!open) return
    const handleKeyDown = (event: globalThis.KeyboardEvent) => {
      if (event.key !== 'Escape') return
      if (hasSidePanel && onCloseSidePanel) {
        onCloseSidePanel()
      } else {
        onClose()
      }
    }
    window.addEventListener('keydown', handleKeyDown)
    return () => window.removeEventListener('keydown', handleKeyDown)
  }, [open, onClose, hasSidePanel, onCloseSidePanel])

  return (
    <AnimatePresence>
      {open && (
        <motion.div
          key="modal"
          initial={{ opacity: 0 }}
          animate={{ opacity: 1 }}
          exit={{ opacity: 0 }}
          transition={{ duration: 0.15 }}
          className="fixed inset-0 z-50 flex items-center justify-center p-0 md:p-4"
        >
          {/* 遮罩：点击关闭 */}
          <div className="absolute inset-0 bg-black/55" onClick={onClose} />

          <div
            className={cn(
              'pointer-events-none relative flex h-[100dvh] w-full items-stretch justify-center md:h-auto',
              hasSidePanel
                ? 'lg:w-full lg:max-w-[min(1260px,calc(100vw-2rem))] lg:gap-3'
                : 'md:w-full',
            )}
          >
            <motion.div
              initial={{ scale: 0.96, y: 8 }}
              animate={{ scale: 1, y: 0 }}
              exit={{ scale: 0.96, y: 8 }}
              transition={{ duration: 0.18, ease: [0.4, 0, 0.2, 1] }}
              className={cn(
                'pointer-events-auto relative h-[100dvh] w-full max-w-none md:h-auto md:max-w-md',
                hasSidePanel && 'lg:shrink-0',
                className,
              )}
            >
              {/* 手机占满动态视口，桌面限高 88vh；标题固定、正文内部滚动，
                  避免长报文或长表单撑出浏览器可视范围。 */}
              <Card
                variant="glass-strong"
                className="flex h-full max-h-none flex-col rounded-none p-4 md:h-auto md:max-h-[88vh] md:rounded-3xl md:p-6"
                role="dialog"
                aria-modal="true"
              >
                <div className="flex shrink-0 items-center justify-between">
                  <h2 className="text-lg font-black tracking-[-0.02em]">{title}</h2>
                  <button
                    type="button"
                    onClick={onClose}
                    title={t('common.cancel')}
                    className="inline-flex h-7 w-7 items-center justify-center rounded-full text-muted-foreground transition-colors hover:bg-black/5 hover:text-foreground focus:outline-none focus-visible:ring-2 focus-visible:ring-ring/40 dark:hover:bg-white/10"
                  >
                    <X className="h-4 w-4" />
                  </button>
                </div>
                {/* min-h-0 让 flex 子项可收缩从而触发滚动;pr-1 给滚动条一点内边距(不用负 margin,
                    避免在其它弹窗里把正文挤进卡片 padding 造成水平溢出/焦点环裁切)。 */}
                <div className="min-h-0 flex-1 overflow-y-auto pr-1 [&_form]:pb-20 md:[&_form]:pb-0 [&_form>div:last-child]:absolute [&_form>div:last-child]:inset-x-4 [&_form>div:last-child]:bottom-4 [&_form>div:last-child]:rounded-2xl [&_form>div:last-child]:border [&_form>div:last-child]:bg-background/95 [&_form>div:last-child]:p-3 [&_form>div:last-child]:shadow-lg md:[&_form>div:last-child]:static md:[&_form>div:last-child]:rounded-none md:[&_form>div:last-child]:border-0 md:[&_form>div:last-child]:bg-transparent md:[&_form>div:last-child]:p-0 md:[&_form>div:last-child]:shadow-none">{children}</div>
              </Card>
            </motion.div>

            {hasSidePanel && (
              <motion.aside
                data-testid="modal-side-panel"
                initial={{ opacity: 0, x: 18 }}
                animate={{ opacity: 1, x: 0 }}
                transition={{ duration: 0.16, ease: [0.4, 0, 0.2, 1] }}
                className="pointer-events-auto fixed inset-0 z-10 flex h-[100dvh] w-full flex-col lg:static lg:z-auto lg:h-[88vh] lg:min-w-0 lg:flex-1"
              >
                {sidePanel}
              </motion.aside>
            )}
          </div>
        </motion.div>
      )}
    </AnimatePresence>
  )
}
