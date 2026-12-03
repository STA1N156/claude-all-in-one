import { ErrorNote } from '@/components/ui/error-note'
import { WorkerEffectiveCard } from '@/features/settings/components/WorkerEffectiveCard'
import { useSettings } from '@/features/settings/hooks'

export default function WorkersSettingsPage() {
  const { data, error } = useSettings()
  return (
    <div className="space-y-6">
      {error != null && <ErrorNote error={error} />}
      <WorkerEffectiveCard workers={data?.workers} desired={data} />
    </div>
  )
}
