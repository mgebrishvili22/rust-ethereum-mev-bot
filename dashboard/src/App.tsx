import React, { useState, useEffect, useRef, useCallback } from 'react'
import {
  AreaChart, Area, BarChart, Bar, PieChart, Pie, Cell,
  XAxis, YAxis, CartesianGrid, Tooltip, ResponsiveContainer, Legend
} from 'recharts'

// Use the page's own origin when served by axum (works on any port).
// Fall back to localhost:3001 when running the dev server (different origin).
const API = window.location.port === '5173' ? 'http://localhost:3001' : window.location.origin
const WS_URL = (window.location.port === '5173' ? 'http://localhost:3001' : window.location.origin)
  .replace(/^http/, 'ws')

// ─── Types ───────────────────────────────────────────────────────────────────

interface Status {
  current_block: number; base_fee_gwei: number; uptime_seconds: number
  dry_run: boolean; paused: boolean; total_pools: number
  total_opportunities: number; total_bundles_submitted: number
  total_bundles_included: number; mempool_rate: number
  total_profit_usd: number; realized_profit_usd: number
}
interface Metrics {
  signals: number; exec_ok: number; broadcast_ok: number; included: number
  signal_to_exec_rate: number; exec_to_broadcast_rate: number
  broadcast_to_included_rate: number
}
interface Kpi {
  signals: number; exec_ok: number; broadcast_ok: number; included: number
  signal_to_exec_pct: number; exec_to_broadcast_pct: number
  broadcast_to_included_pct: number; estimated_pnl_usd: number; realized_pnl_usd: number
  miss_reasons: { gas: number; stale: number; exec: number; builder: number; reverted: number; expired: number; fee: number }
}
interface Opportunity {
  id: string; strategy: string; expected_profit_usd: number; gas_cost_usd: number
  target_block: number; success_probability: number | null; timestamp: string; status: string
}
interface Bundle {
  tx_hash: string; target_block: number; strategy: string; status: string
  submitted_at: string; profit_usd: number | null
}
interface StrategyStats { name: string; opportunities_found: number; successes: number; success_rate: number }
interface KpiDay {
  date: string; signals: number; exec_ok: number; estimated_pnl_usd: number; realized_pnl_usd: number
}
interface AttemptStats {
  strategy: string; attempts: number; exec_ok: number; filtered: number
  exec_rate_pct: number; total_net_usd: number; best_net_usd: number; avg_net_usd: number
}
interface LiveEvent { ts: number; type: string; text: string; color: string }

// ─── Helpers ─────────────────────────────────────────────────────────────────

const fmt$ = (v: number) => v >= 1000 ? `$${(v/1000).toFixed(1)}k` : `$${v.toFixed(2)}`
const fmtNum = (v: number) => v >= 1e6 ? `${(v/1e6).toFixed(1)}M` : v >= 1000 ? `${(v/1000).toFixed(1)}k` : `${v}`
const uptime = (secs: number) => {
  const h = Math.floor(secs/3600), m = Math.floor((secs%3600)/60), s = secs%60
  return h > 0 ? `${h}h ${m}m` : m > 0 ? `${m}m ${s}s` : `${s}s`
}

const STRATEGY_COLORS: Record<string, string> = {
  AtomicArb: '#6366f1', FlashLoanArb: '#10b981', CyclicArbitrage: '#f59e0b',
  Backrun: '#ef4444', Sandwich: '#8b5cf6', JitLiquidity: '#06b6d4',
}
const stratColor = (name: string) => STRATEGY_COLORS[name] ?? '#94a3b8'

const PIE_COLORS = ['#ef4444','#f59e0b','#6366f1','#10b981','#06b6d4','#8b5cf6','#ec4899']

// ─── Components ──────────────────────────────────────────────────────────────

function Card({ title, children, className = '' }: { title?: string; children: React.ReactNode; className?: string }) {
  return (
    <div className={`bg-gray-800 border border-gray-700 rounded-xl p-5 ${className}`}>
      {title && <div className="text-xs font-semibold text-gray-400 uppercase tracking-wider mb-3">{title}</div>}
      {children}
    </div>
  )
}

function StatCard({ label, value, sub, color = 'text-white' }: { label: string; value: string; sub?: string; color?: string }) {
  return (
    <div className="bg-gray-800 border border-gray-700 rounded-xl p-4">
      <div className="text-xs text-gray-400 uppercase tracking-wider mb-1">{label}</div>
      <div className={`text-2xl font-bold font-mono ${color}`}>{value}</div>
      {sub && <div className="text-xs text-gray-500 mt-1">{sub}</div>}
    </div>
  )
}

function Badge({ on, children }: { on: boolean; children: React.ReactNode }) {
  return (
    <span className={`inline-flex items-center gap-1.5 px-3 py-1.5 rounded-md text-xs font-semibold
      ${on ? 'bg-emerald-900/50 text-emerald-300 border border-emerald-800' : 'bg-red-900/50 text-red-300 border border-red-800'}`}>
      <span className={`w-1.5 h-1.5 rounded-full ${on ? 'bg-emerald-400 animate-pulse' : 'bg-red-400'}`}></span>
      {children}
    </span>
  )
}

// ─── Main App ─────────────────────────────────────────────────────────────────

export default function App() {
  const [status, setStatus] = useState<Status | null>(null)
  const [metrics, setMetrics] = useState<Metrics | null>(null)
  const [kpi, setKpi] = useState<Kpi | null>(null)
  const [opportunities, setOpportunities] = useState<Opportunity[]>([])
  const [bundles, setBundles] = useState<Bundle[]>([])
  const [strategies, setStrategies] = useState<StrategyStats[]>([])
  const [kpiHistory, setKpiHistory] = useState<KpiDay[]>([])
  const [attemptStats, setAttemptStats] = useState<AttemptStats[]>([])
  const [liveEvents, setLiveEvents] = useState<LiveEvent[]>([])
  const [connected, setConnected] = useState(false)
  const [wsConnected, setWsConnected] = useState(false)
  const [activeTab, setActiveTab] = useState<'overview' | 'strategies' | 'history' | 'feed'>('overview')
  const [lifecycle, setLifecycle] = useState<'online' | 'shutting_down' | 'restarting' | 'offline'>('offline')
  const [confirmAction, setConfirmAction] = useState<null | 'shutdown' | 'restart'>(null)
  const wsRef = useRef<WebSocket | null>(null)
  const eventIdRef = useRef(0)

  const pushEvent = useCallback((type: string, text: string, color: string) => {
    const ev: LiveEvent = { ts: Date.now(), type, text, color }
    eventIdRef.current++
    setLiveEvents(prev => [ev, ...prev].slice(0, 50))
  }, [])

  // REST polling
  useEffect(() => {
    const fetch$ = async () => {
      try {
        const [s, m, k, o, b, strat, hist, att] = await Promise.all([
          fetch(`${API}/api/status`).then(r => r.json()),
          fetch(`${API}/api/metrics`).then(r => r.json()),
          fetch(`${API}/api/kpi`).then(r => r.json()),
          fetch(`${API}/api/opportunities`).then(r => r.json()),
          fetch(`${API}/api/bundles`).then(r => r.json()),
          fetch(`${API}/api/strategies`).then(r => r.json()),
          fetch(`${API}/api/history/kpi`).then(r => r.json()),
          fetch(`${API}/api/history/attempts`).then(r => r.json()),
        ])
        setStatus(s); setMetrics(m); setKpi(k)
        setOpportunities(o); setBundles(b); setStrategies(strat)
        setKpiHistory(Array.isArray(hist) ? hist : [])
        setAttemptStats(att?.strategy_stats ?? [])
        setConnected(true)
        setLifecycle(prev => (prev === 'offline' ? 'online' : prev === 'restarting' ? 'online' : prev))
      } catch { setConnected(false); setLifecycle(prev => prev === 'online' ? 'offline' : prev) }
    }
    fetch$()
    const id = setInterval(fetch$, 5000)
    return () => clearInterval(id)
  }, [])

  // WebSocket
  useEffect(() => {
    const connect = () => {
      const ws = new WebSocket(`${WS_URL}/ws/events`)
      wsRef.current = ws
      ws.onopen = () => {
        setWsConnected(true)
        setLifecycle('online')
        pushEvent('sys', 'WebSocket connected', '#10b981')
      }
      ws.onmessage = (e) => {
        const ev = JSON.parse(e.data)
        switch (ev.type) {
          case 'NewBlock':
            setStatus(s => s ? { ...s, current_block: ev.block_number, base_fee_gwei: ev.base_fee_gwei } : s)
            pushEvent('block', `Block ${ev.block_number.toLocaleString()} • ${ev.base_fee_gwei.toFixed(4)} gwei`, '#6366f1')
            break
          case 'GasUpdate':
            setStatus(s => s ? { ...s, base_fee_gwei: ev.base_fee_gwei } : s)
            break
          case 'OpportunityFound':
            pushEvent('opp', `${ev.strategy} • +${fmt$(ev.expected_profit_usd)} • block ${ev.target_block}`, '#f59e0b')
            break
          case 'BundleSubmitted':
            setStatus(s => s ? { ...s, total_bundles_submitted: (s.total_bundles_submitted ?? 0) + 1 } : s)
            pushEvent('bundle', `Bundle submitted • ${ev.relays?.join(', ')}`, '#10b981')
            break
          case 'BundleIncluded':
            setStatus(s => s ? { ...s, total_bundles_included: (s.total_bundles_included ?? 0) + 1 } : s)
            pushEvent('included', `Bundle INCLUDED • block ${ev.block_number} • ${fmt$(ev.profit_usd)}`, '#22c55e')
            break
          case 'BundleFailed':
            pushEvent('failed', `Bundle FAILED • ${ev.reason}`, '#ef4444')
            break
          case 'MempoolRate':
            setStatus(s => s ? { ...s, mempool_rate: ev.txs_per_second } : s)
            break
        }
      }
      ws.onclose = () => {
        setWsConnected(false)
        setLifecycle(prev => prev === 'online' ? 'offline' : prev)
        pushEvent('sys', 'WebSocket disconnected — reconnecting...', '#ef4444')
        setTimeout(connect, 3000)
      }
      ws.onerror = () => ws.close()
    }
    connect()
    return () => wsRef.current?.close()
  }, [pushEvent])

  const handlePause = async () => {
    await fetch(`${API}/api/control/pause`, { method: 'POST' })
    setStatus(s => s ? { ...s, paused: true } : s)
  }
  const handleResume = async () => {
    await fetch(`${API}/api/control/resume`, { method: 'POST' })
    setStatus(s => s ? { ...s, paused: false } : s)
  }
  const handleShutdown = async () => {
    setConfirmAction(null)
    setLifecycle('shutting_down')
    pushEvent('sys', 'Shutdown command sent — bot will exit in ~1s', '#ef4444')
    try { await fetch(`${API}/api/control/shutdown`, { method: 'POST' }) } catch { /* expected */ }
    setTimeout(() => setLifecycle('offline'), 2000)
  }
  const handleRestart = async () => {
    setConfirmAction(null)
    setLifecycle('restarting')
    pushEvent('sys', 'Restart command sent — new process will start in ~1s', '#f59e0b')
    try { await fetch(`${API}/api/control/restart`, { method: 'POST' }) } catch { /* expected */ }
    // lifecycle will auto-flip to 'online' when REST polling reconnects
  }

  // Lifecycle-aware loading/offline screen
  if (!connected || !status || !metrics || lifecycle !== 'online') {
    const msg = lifecycle === 'shutting_down'
      ? { icon: '🔴', title: 'Shutting Down...', sub: 'Bot process is exiting', color: '#ef4444', spin: true }
      : lifecycle === 'restarting'
      ? { icon: '🔄', title: 'Restarting Bot...', sub: 'New process is starting up (~20-30s)', color: '#f59e0b', spin: true }
      : { icon: 'Ξ', title: 'Bot Offline', sub: 'Waiting for bot on port 3001 — auto-reconnecting...', color: '#6366f1', spin: false }
    return (
      <div style={{ minHeight: '100vh', background: '#0f172a', display: 'flex', alignItems: 'center', justifyContent: 'center', flexDirection: 'column', gap: 24 }}>
        <div style={{ textAlign: 'center', color: '#94a3b8' }}>
          <div style={{ fontSize: 64, marginBottom: 16, animation: msg.spin ? 'spin 1.5s linear infinite' : 'none' }}>{msg.icon}</div>
          <div style={{ fontSize: 22, color: 'white', fontWeight: 700, marginBottom: 8 }}>{msg.title}</div>
          <div style={{ fontSize: 14, color: '#64748b' }}>{msg.sub}</div>
        </div>
        {lifecycle === 'offline' && (
          <div style={{ display: 'flex', gap: 12 }}>
            <button onClick={() => window.location.reload()}
              style={{ padding: '10px 24px', borderRadius: 8, background: '#1e293b', color: '#94a3b8', border: '1px solid #334155', cursor: 'pointer', fontSize: 13 }}>
              🔁 Retry Now
            </button>
          </div>
        )}
        <style>{`@keyframes spin { from { transform: rotate(0deg); } to { transform: rotate(360deg); } }`}</style>
      </div>
    )
  }

  // ─── Derived data ──────────────────────────────────────────────────────────

  const missReasons = kpi ? Object.entries(kpi.miss_reasons)
    .map(([name, value]) => ({ name: name.charAt(0).toUpperCase() + name.slice(1), value }))
    .filter(d => d.value > 0) : []

  const stratBarData = attemptStats
    .sort((a, b) => b.total_net_usd - a.total_net_usd)
    .slice(0, 6)
    .map(s => ({ name: s.strategy.replace('Arbitrage', 'Arb'), attempts: s.attempts, exec_ok: s.exec_ok, pnl: parseFloat(s.total_net_usd.toFixed(2)) }))

  const historyChartData = kpiHistory.map(d => ({
    date: d.date?.slice(5) ?? '', // MM-DD
    estimated: parseFloat((d.estimated_pnl_usd ?? 0).toFixed(2)),
    realized: parseFloat((d.realized_pnl_usd ?? 0).toFixed(2)),
    signals: d.signals ?? 0,
  }))

  const funnelData = [
    { name: 'Signals', value: metrics.signals, pct: 100, color: '#6366f1' },
    { name: 'Exec OK', value: metrics.exec_ok, pct: metrics.signal_to_exec_rate * 100, color: '#10b981' },
    { name: 'Broadcast', value: metrics.broadcast_ok, pct: metrics.exec_to_broadcast_rate * 100, color: '#f59e0b' },
    { name: 'Included', value: metrics.included, pct: metrics.broadcast_to_included_rate * 100, color: '#22c55e' },
  ]

  // ─── Render ────────────────────────────────────────────────────────────────

  return (
    <div className="min-h-screen text-white" style={{ background: '#0f172a', fontFamily: "'Inter', system-ui, sans-serif" }}>
      {/* ── Header ── */}
      <div style={{ background: '#1e293b', borderBottom: '1px solid #334155', padding: '12px 24px' }} className="flex items-center justify-between">
        <div className="flex items-center gap-4">
          <span style={{ fontSize: 24 }}>Ξ</span>
          <div>
            <div style={{ fontWeight: 700, fontSize: 16, color: '#f1f5f9' }}>MEV Bot MEV Bot GT3 RS</div>
            <div style={{ fontSize: 11, color: '#64748b' }}>Block {status.current_block.toLocaleString()}</div>
          </div>
          <div className="flex gap-2 ml-4">
            <Badge on={!status.dry_run}>{status.dry_run ? 'DRY RUN' : 'LIVE'}</Badge>
            <Badge on={!status.paused}>{status.paused ? 'PAUSED' : 'RUNNING'}</Badge>
            <Badge on={wsConnected}>{wsConnected ? 'WS LIVE' : 'WS OFF'}</Badge>
          </div>
        </div>

        <div className="flex items-center gap-3">
          {/* Gas + block mini stats */}
          <div style={{ textAlign: 'right', marginRight: 8 }}>
            <div style={{ fontSize: 12, color: '#94a3b8' }}>
              ⛽ {status.base_fee_gwei.toFixed(4)} gwei
              &nbsp;•&nbsp;
              📡 {status.mempool_rate.toFixed(1)} tx/s
            </div>
            <div style={{ fontSize: 11, color: '#475569' }}>Uptime: {uptime(status.uptime_seconds)}</div>
          </div>
          {/* Pause/Resume */}
          <button onClick={handlePause} disabled={status.paused}
            style={{ padding: '6px 12px', borderRadius: 8, fontSize: 12, fontWeight: 600, cursor: 'pointer', background: status.paused ? '#1e293b' : '#7f1d1d', color: status.paused ? '#475569' : '#fca5a5', border: '1px solid #450a0a' }}>
            ⏸ Pause
          </button>
          <button onClick={handleResume} disabled={!status.paused}
            style={{ padding: '6px 12px', borderRadius: 8, fontSize: 12, fontWeight: 600, cursor: 'pointer', background: !status.paused ? '#1e293b' : '#14532d', color: !status.paused ? '#475569' : '#86efac', border: '1px solid #14532d' }}>
            ▶ Resume
          </button>
          {/* Divider */}
          <div style={{ width: 1, height: 28, background: '#334155', margin: '0 4px' }} />
          {/* Restart */}
          <button onClick={() => setConfirmAction('restart')}
            style={{ padding: '6px 12px', borderRadius: 8, fontSize: 12, fontWeight: 600, cursor: 'pointer', background: '#1c1917', color: '#fbbf24', border: '1px solid #78350f' }}>
            🔄 Restart
          </button>
          {/* Shutdown */}
          <button onClick={() => setConfirmAction('shutdown')}
            style={{ padding: '6px 12px', borderRadius: 8, fontSize: 12, fontWeight: 700, cursor: 'pointer', background: '#450a0a', color: '#fca5a5', border: '1px solid #7f1d1d' }}>
            ⏻ Shutdown
          </button>
        </div>
      </div>

      {/* ── Tabs ── */}
      <div style={{ background: '#1e293b', padding: '0 24px', borderBottom: '1px solid #334155' }} className="flex gap-0">
        {(['overview', 'strategies', 'history', 'feed'] as const).map(tab => (
          <button key={tab} onClick={() => setActiveTab(tab)}
            style={{ padding: '12px 20px', fontSize: 13, fontWeight: 600, background: 'none', border: 'none', cursor: 'pointer', textTransform: 'capitalize',
              color: activeTab === tab ? '#6366f1' : '#64748b',
              borderBottom: activeTab === tab ? '2px solid #6366f1' : '2px solid transparent' }}>
            {tab === 'overview' ? '📊 Overview' : tab === 'strategies' ? '🎯 Strategies' : tab === 'history' ? '📈 History' : '⚡ Live Feed'}
          </button>
        ))}
      </div>

      <div style={{ padding: '20px 24px', maxWidth: 1600 }}>

        {/* ═══════ OVERVIEW TAB ═══════ */}
        {activeTab === 'overview' && (
          <>
            {/* Stat row */}
            <div className="grid gap-4 mb-5" style={{ gridTemplateColumns: 'repeat(auto-fill, minmax(160px, 1fr))' }}>
              <StatCard label="Pools Indexed" value={fmtNum(status.total_pools)} color="text-indigo-400" />
              <StatCard label="Signals Today" value={fmtNum(metrics.signals)} color="text-blue-400" />
              <StatCard label="Exec OK" value={fmtNum(metrics.exec_ok)} sub={`${(metrics.signal_to_exec_rate*100).toFixed(1)}% conversion`} color="text-emerald-400" />
              <StatCard label="Bundles Sent" value={fmtNum(status.total_bundles_submitted)} color="text-yellow-400" />
              <StatCard label="Included" value={fmtNum(status.total_bundles_included)} color="text-green-400" />
              <StatCard label="Est. P&L" value={fmt$(status.total_profit_usd)} color="text-emerald-300" />
              <StatCard label="Realized" value={fmt$(status.realized_profit_usd)} color="text-green-400" />
            </div>

            {/* Row: Funnel + Miss Reasons */}
            <div className="grid gap-5 mb-5" style={{ gridTemplateColumns: '1fr 1fr' }}>
              <Card title="Execution Funnel">
                <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                  {funnelData.map(f => (
                    <div key={f.name}>
                      <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: 4, fontSize: 12 }}>
                        <span style={{ color: '#94a3b8' }}>{f.name}</span>
                        <span style={{ color: 'white', fontWeight: 600 }}>{fmtNum(f.value)} <span style={{ color: '#64748b' }}>({f.pct.toFixed(1)}%)</span></span>
                      </div>
                      <div style={{ background: '#1e293b', borderRadius: 4, height: 8, overflow: 'hidden' }}>
                        <div style={{ width: `${Math.max(f.pct, 1)}%`, height: '100%', background: f.color, borderRadius: 4, transition: 'width 0.5s' }} />
                      </div>
                    </div>
                  ))}
                </div>
              </Card>

              <Card title="Miss Reasons">
                {missReasons.length > 0 ? (
                  <ResponsiveContainer width="100%" height={180}>
                    <PieChart>
                      <Pie data={missReasons} dataKey="value" nameKey="name" cx="50%" cy="50%" outerRadius={70} label={({ name, value }) => `${name}: ${value}`} labelLine={false}>
                        {missReasons.map((_, i) => <Cell key={i} fill={PIE_COLORS[i % PIE_COLORS.length]} />)}
                      </Pie>
                      <Tooltip contentStyle={{ background: '#1e293b', border: '1px solid #334155', borderRadius: 8 }} />
                    </PieChart>
                  </ResponsiveContainer>
                ) : (
                  <div style={{ height: 180, display: 'flex', alignItems: 'center', justifyContent: 'center', color: '#475569', fontSize: 13 }}>
                    No misses recorded yet
                  </div>
                )}
              </Card>
            </div>

            {/* Row: Recent Opportunities + Bundles */}
            <div className="grid gap-5" style={{ gridTemplateColumns: '1fr 1fr' }}>
              <Card title={`Recent Opportunities (${opportunities.length})`}>
                <div style={{ maxHeight: 340, overflowY: 'auto', display: 'flex', flexDirection: 'column', gap: 6 }}>
                  {opportunities.slice(0, 15).map(opp => (
                    <div key={opp.id} style={{ background: '#1e293b', borderRadius: 8, padding: '8px 12px', display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                      <div>
                        <div style={{ display: 'flex', alignItems: 'center', gap: 6, marginBottom: 2 }}>
                          <span style={{ width: 10, height: 10, borderRadius: '50%', background: stratColor(opp.strategy), flexShrink: 0 }}></span>
                          <span style={{ fontSize: 13, fontWeight: 600, color: '#e2e8f0' }}>{opp.strategy}</span>
                        </div>
                        <div style={{ fontSize: 11, color: '#475569' }}>
                          Block {opp.target_block} • {new Date(opp.timestamp).toLocaleTimeString()}
                          {opp.success_probability !== null && <span style={{ color: '#6366f1' }}> • {(opp.success_probability*100).toFixed(0)}%</span>}
                        </div>
                      </div>
                      <div style={{ textAlign: 'right' }}>
                        <div style={{ fontSize: 14, fontWeight: 700, color: '#10b981' }}>{fmt$(opp.expected_profit_usd)}</div>
                        <div style={{ fontSize: 11, color: '#475569' }}>gas {fmt$(opp.gas_cost_usd)}</div>
                      </div>
                    </div>
                  ))}
                </div>
              </Card>

              <Card title={`Recent Bundles (${bundles.length})`}>
                <div style={{ maxHeight: 340, overflowY: 'auto', display: 'flex', flexDirection: 'column', gap: 6 }}>
                  {bundles.slice(0, 15).map((b, i) => {
                    const statusColor = b.status === 'Included' ? '#22c55e' : b.status === 'DryRun' ? '#6366f1' : b.status === 'Broadcasted' ? '#f59e0b' : '#ef4444'
                    return (
                      <div key={`${b.tx_hash}-${i}`} style={{ background: '#1e293b', borderRadius: 8, padding: '8px 12px', display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                        <div>
                          <div style={{ display: 'flex', alignItems: 'center', gap: 6, marginBottom: 2 }}>
                            <span style={{ width: 8, height: 8, borderRadius: '50%', background: statusColor, flexShrink: 0 }}></span>
                            <span style={{ fontSize: 13, fontWeight: 600, color: '#e2e8f0' }}>{b.strategy}</span>
                            <span style={{ fontSize: 10, padding: '1px 6px', borderRadius: 4, background: `${statusColor}20`, color: statusColor, border: `1px solid ${statusColor}40` }}>{b.status}</span>
                          </div>
                          <div style={{ fontSize: 11, color: '#475569', fontFamily: 'monospace' }}>{b.tx_hash.slice(0, 24)}…</div>
                        </div>
                        {b.profit_usd !== null && (
                          <div style={{ fontSize: 14, fontWeight: 700, color: '#10b981' }}>{fmt$(b.profit_usd)}</div>
                        )}
                      </div>
                    )
                  })}
                </div>
              </Card>
            </div>
          </>
        )}

        {/* ═══════ STRATEGIES TAB ═══════ */}
        {activeTab === 'strategies' && (
          <>
            <div className="grid gap-5 mb-5" style={{ gridTemplateColumns: '1fr 1fr' }}>
              <Card title="Strategy P&L (from telemetry)">
                <ResponsiveContainer width="100%" height={250}>
                  <BarChart data={stratBarData} margin={{ top: 4, right: 8, left: 0, bottom: 4 }}>
                    <CartesianGrid strokeDasharray="3 3" stroke="#1e293b" />
                    <XAxis dataKey="name" tick={{ fill: '#64748b', fontSize: 11 }} />
                    <YAxis tick={{ fill: '#64748b', fontSize: 11 }} tickFormatter={v => `$${v}`} />
                    <Tooltip contentStyle={{ background: '#1e293b', border: '1px solid #334155', borderRadius: 8 }} formatter={(v: number) => [`$${v.toFixed(2)}`, 'Net P&L']} />
                    <Bar dataKey="pnl" radius={[4, 4, 0, 0]}>
                      {stratBarData.map((entry, i) => <Cell key={i} fill={stratColor(entry.name)} />)}
                    </Bar>
                  </BarChart>
                </ResponsiveContainer>
              </Card>

              <Card title="Attempts vs Exec (from telemetry)">
                <ResponsiveContainer width="100%" height={250}>
                  <BarChart data={stratBarData} margin={{ top: 4, right: 8, left: 0, bottom: 4 }}>
                    <CartesianGrid strokeDasharray="3 3" stroke="#1e293b" />
                    <XAxis dataKey="name" tick={{ fill: '#64748b', fontSize: 11 }} />
                    <YAxis tick={{ fill: '#64748b', fontSize: 11 }} />
                    <Tooltip contentStyle={{ background: '#1e293b', border: '1px solid #334155', borderRadius: 8 }} />
                    <Legend wrapperStyle={{ fontSize: 11 }} />
                    <Bar dataKey="attempts" name="Attempts" fill="#334155" radius={[2, 2, 0, 0]} />
                    <Bar dataKey="exec_ok" name="Exec OK" fill="#10b981" radius={[2, 2, 0, 0]} />
                  </BarChart>
                </ResponsiveContainer>
              </Card>
            </div>

            <Card title="Strategy Detail (Live Session)">
              <div style={{ overflowX: 'auto' }}>
                <table style={{ width: '100%', borderCollapse: 'collapse', fontSize: 13 }}>
                  <thead>
                    <tr style={{ borderBottom: '1px solid #334155', color: '#64748b', textAlign: 'left' }}>
                      <th style={{ padding: '8px 12px' }}>Strategy</th>
                      <th style={{ padding: '8px 12px', textAlign: 'right' }}>Opps Found</th>
                      <th style={{ padding: '8px 12px', textAlign: 'right' }}>Successes</th>
                      <th style={{ padding: '8px 12px', textAlign: 'right' }}>Success Rate</th>
                      <th style={{ padding: '8px 12px', textAlign: 'right' }}>Total Attempts</th>
                      <th style={{ padding: '8px 12px', textAlign: 'right' }}>Est. P&L</th>
                      <th style={{ padding: '8px 12px', textAlign: 'right' }}>Best Trade</th>
                      <th style={{ padding: '8px 12px', textAlign: 'right' }}>Avg P&L</th>
                    </tr>
                  </thead>
                  <tbody>
                    {strategies.map(s => {
                      const atts = attemptStats.find(a => a.strategy === s.name)
                      return (
                        <tr key={s.name} style={{ borderBottom: '1px solid #1e293b', color: '#cbd5e1' }}>
                          <td style={{ padding: '10px 12px' }}>
                            <div className="flex items-center gap-2">
                              <span style={{ width: 10, height: 10, borderRadius: '50%', background: stratColor(s.name), display: 'inline-block' }}></span>
                              <span style={{ fontWeight: 600 }}>{s.name}</span>
                            </div>
                          </td>
                          <td style={{ padding: '10px 12px', textAlign: 'right' }}>{s.opportunities_found}</td>
                          <td style={{ padding: '10px 12px', textAlign: 'right', color: '#10b981' }}>{s.successes}</td>
                          <td style={{ padding: '10px 12px', textAlign: 'right' }}>
                            <span style={{ color: s.success_rate > 0.5 ? '#10b981' : s.success_rate > 0.2 ? '#f59e0b' : '#ef4444' }}>
                              {(s.success_rate * 100).toFixed(1)}%
                            </span>
                          </td>
                          <td style={{ padding: '10px 12px', textAlign: 'right', color: '#64748b' }}>{atts?.attempts ?? '-'}</td>
                          <td style={{ padding: '10px 12px', textAlign: 'right', color: '#10b981', fontWeight: 600 }}>{atts ? fmt$(atts.total_net_usd) : '-'}</td>
                          <td style={{ padding: '10px 12px', textAlign: 'right', color: '#6366f1' }}>{atts ? fmt$(atts.best_net_usd) : '-'}</td>
                          <td style={{ padding: '10px 12px', textAlign: 'right', color: '#94a3b8' }}>{atts ? fmt$(atts.avg_net_usd) : '-'}</td>
                        </tr>
                      )
                    })}
                  </tbody>
                </table>
              </div>
            </Card>
          </>
        )}

        {/* ═══════ HISTORY TAB ═══════ */}
        {activeTab === 'history' && (
          <>
            <Card title="Daily Estimated P&L History" className="mb-5">
              <ResponsiveContainer width="100%" height={280}>
                <AreaChart data={historyChartData} margin={{ top: 4, right: 16, left: 0, bottom: 4 }}>
                  <defs>
                    <linearGradient id="pnlGrad" x1="0" y1="0" x2="0" y2="1">
                      <stop offset="5%" stopColor="#10b981" stopOpacity={0.3} />
                      <stop offset="95%" stopColor="#10b981" stopOpacity={0} />
                    </linearGradient>
                    <linearGradient id="realGrad" x1="0" y1="0" x2="0" y2="1">
                      <stop offset="5%" stopColor="#6366f1" stopOpacity={0.3} />
                      <stop offset="95%" stopColor="#6366f1" stopOpacity={0} />
                    </linearGradient>
                  </defs>
                  <CartesianGrid strokeDasharray="3 3" stroke="#1e293b" />
                  <XAxis dataKey="date" tick={{ fill: '#64748b', fontSize: 11 }} />
                  <YAxis tick={{ fill: '#64748b', fontSize: 11 }} tickFormatter={v => `$${v}`} />
                  <Tooltip contentStyle={{ background: '#1e293b', border: '1px solid #334155', borderRadius: 8 }} formatter={(v: number, name: string) => [`$${v.toFixed(2)}`, name === 'estimated' ? 'Est. P&L' : 'Realized P&L']} />
                  <Legend wrapperStyle={{ fontSize: 11, color: '#94a3b8' }} />
                  <Area type="monotone" dataKey="estimated" name="Estimated" stroke="#10b981" fill="url(#pnlGrad)" strokeWidth={2} dot={false} />
                  <Area type="monotone" dataKey="realized" name="Realized" stroke="#6366f1" fill="url(#realGrad)" strokeWidth={2} dot={false} />
                </AreaChart>
              </ResponsiveContainer>
            </Card>

            <Card title="Daily Signal Volume">
              <ResponsiveContainer width="100%" height={200}>
                <BarChart data={historyChartData} margin={{ top: 4, right: 16, left: 0, bottom: 4 }}>
                  <CartesianGrid strokeDasharray="3 3" stroke="#1e293b" />
                  <XAxis dataKey="date" tick={{ fill: '#64748b', fontSize: 11 }} />
                  <YAxis tick={{ fill: '#64748b', fontSize: 11 }} />
                  <Tooltip contentStyle={{ background: '#1e293b', border: '1px solid #334155', borderRadius: 8 }} />
                  <Bar dataKey="signals" name="Signals" fill="#6366f1" radius={[3, 3, 0, 0]} />
                </BarChart>
              </ResponsiveContainer>
            </Card>

            <div className="grid gap-5 mt-5" style={{ gridTemplateColumns: 'repeat(auto-fill, minmax(200px, 1fr))' }}>
              {kpiHistory.map(d => (
                <div key={d.date} style={{ background: '#1e293b', borderRadius: 10, padding: '14px 16px', border: '1px solid #334155' }}>
                  <div style={{ fontSize: 12, fontWeight: 700, color: '#94a3b8', marginBottom: 8 }}>{d.date}</div>
                  <div style={{ fontSize: 11, color: '#475569', marginBottom: 4 }}>Signals: <span style={{ color: '#6366f1' }}>{d.signals}</span></div>
                  <div style={{ fontSize: 11, color: '#475569', marginBottom: 4 }}>Exec OK: <span style={{ color: '#10b981' }}>{d.exec_ok}</span></div>
                  <div style={{ fontSize: 13, fontWeight: 700, color: '#10b981' }}>{fmt$(d.estimated_pnl_usd ?? 0)}</div>
                  <div style={{ fontSize: 10, color: '#475569' }}>est. P&L</div>
                </div>
              ))}
            </div>
          </>
        )}

        {/* ═══════ LIVE FEED TAB ═══════ */}
        {activeTab === 'feed' && (
          <Card title={`Live Event Feed (${liveEvents.length} events)`}>
            <div style={{ maxHeight: '70vh', overflowY: 'auto', display: 'flex', flexDirection: 'column', gap: 4 }}>
              {liveEvents.length === 0 && (
                <div style={{ color: '#475569', fontSize: 13, padding: 20, textAlign: 'center' }}>Waiting for events...</div>
              )}
              {liveEvents.map((ev, i) => (
                <div key={i} style={{ display: 'flex', alignItems: 'center', gap: 10, padding: '6px 10px', background: '#1e293b', borderRadius: 6, borderLeft: `3px solid ${ev.color}` }}>
                  <span style={{ fontSize: 10, color: '#475569', fontFamily: 'monospace', flexShrink: 0 }}>
                    {new Date(ev.ts).toLocaleTimeString()}
                  </span>
                  <span style={{ fontSize: 11, fontWeight: 600, color: ev.color, textTransform: 'uppercase', flexShrink: 0, width: 60 }}>{ev.type}</span>
                  <span style={{ fontSize: 12, color: '#cbd5e1' }}>{ev.text}</span>
                </div>
              ))}
            </div>
          </Card>
        )}

      </div>

      {/* ── Confirmation Modal ── */}
      {confirmAction && (
        <div style={{ position: 'fixed', inset: 0, background: 'rgba(0,0,0,0.75)', display: 'flex', alignItems: 'center', justifyContent: 'center', zIndex: 9999 }}
          onClick={() => setConfirmAction(null)}>
          <div style={{ background: '#1e293b', border: `1px solid ${confirmAction === 'shutdown' ? '#7f1d1d' : '#78350f'}`, borderRadius: 16, padding: 32, maxWidth: 420, width: '90%', boxShadow: '0 25px 50px rgba(0,0,0,0.5)' }}
            onClick={e => e.stopPropagation()}>
            <div style={{ fontSize: 40, marginBottom: 16, textAlign: 'center' }}>
              {confirmAction === 'shutdown' ? '⚠️' : '🔄'}
            </div>
            <div style={{ fontSize: 20, fontWeight: 700, color: 'white', textAlign: 'center', marginBottom: 10 }}>
              {confirmAction === 'shutdown' ? 'Shut Down Bot?' : 'Restart Bot?'}
            </div>
            <div style={{ fontSize: 13, color: '#94a3b8', textAlign: 'center', marginBottom: 28, lineHeight: 1.6 }}>
              {confirmAction === 'shutdown'
                ? 'This will terminate the bot process entirely. The dashboard will go offline. You will need to restart the bot manually from the command line.'
                : 'This will stop the current bot process and immediately launch a new one. The dashboard will reconnect automatically in ~20-30 seconds.'}
            </div>
            <div style={{ display: 'flex', gap: 12, justifyContent: 'center' }}>
              <button onClick={() => setConfirmAction(null)}
                style={{ padding: '10px 24px', borderRadius: 8, background: '#334155', color: '#94a3b8', border: 'none', cursor: 'pointer', fontWeight: 600, fontSize: 13 }}>
                Cancel
              </button>
              <button onClick={confirmAction === 'shutdown' ? handleShutdown : handleRestart}
                style={{ padding: '10px 24px', borderRadius: 8, border: 'none', cursor: 'pointer', fontWeight: 700, fontSize: 13,
                  background: confirmAction === 'shutdown' ? '#7f1d1d' : '#78350f',
                  color: confirmAction === 'shutdown' ? '#fca5a5' : '#fde68a' }}>
                {confirmAction === 'shutdown' ? '⏻ Confirm Shutdown' : '🔄 Confirm Restart'}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  )
}
