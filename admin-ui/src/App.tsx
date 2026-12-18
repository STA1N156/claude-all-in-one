import { BrowserRouter, Navigate, Route, Routes } from 'react-router-dom'

import { AppShell } from '@/components/layout/AppShell'
import { RequireAuth } from '@/features/auth/RequireAuth'
import { ROUTER_BASENAME } from '@/lib/api'
import AccountsPage from '@/pages/AccountsPage'
import ApiKeysPage from '@/pages/ApiKeysPage'
import DashboardPage from '@/pages/DashboardPage'
import GroupsPage from '@/pages/GroupsPage'
import LoginPage from '@/pages/LoginPage'
import NodesPage from '@/pages/NodesPage'
import RefusalsPage from '@/pages/RefusalsPage'
import RequestLogsPage from '@/pages/RequestLogsPage'
import SettingsPage from '@/pages/SettingsPage'
import GeneralSettingsPage from '@/pages/settings/GeneralSettingsPage'
import GuardSettingsPage from '@/pages/settings/GuardSettingsPage'
import ProviderSettingsPage from '@/pages/settings/ProviderSettingsPage'
import WorkersSettingsPage from '@/pages/settings/WorkersSettingsPage'
import UsagePage from '@/pages/UsagePage'

export default function App() {
  return (
    <BrowserRouter basename={ROUTER_BASENAME}>
      <Routes>
        <Route path="/login" element={<LoginPage />} />
        <Route
          element={
            <RequireAuth>
              <AppShell />
            </RequireAuth>
          }
        >
          <Route index element={<DashboardPage />} />
          <Route path="usage" element={<UsagePage />} />
          <Route path="accounts" element={<AccountsPage />} />
          <Route path="keys" element={<ApiKeysPage />} />
          <Route path="groups" element={<GroupsPage />} />
          <Route path="nodes" element={<NodesPage />} />
          <Route path="settings" element={<SettingsPage />}>
            <Route index element={<Navigate to="general" replace />} />
            <Route path="general" element={<GeneralSettingsPage />} />
            <Route path="guard" element={<GuardSettingsPage />} />
            <Route path="providers/:id" element={<ProviderSettingsPage />} />
            <Route path="workers" element={<WorkersSettingsPage />} />
          </Route>
          <Route path="logs" element={<RequestLogsPage />} />
          <Route path="refusals" element={<RefusalsPage />} />
        </Route>
        <Route path="*" element={<Navigate to="/" replace />} />
      </Routes>
    </BrowserRouter>
  )
}
