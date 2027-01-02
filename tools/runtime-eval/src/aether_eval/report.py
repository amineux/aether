"""Offline report; unsupported security checks can never appear as passing."""
import html
from .common import atomic_text


def render(result, output):
    esc = lambda x: html.escape(str(x), quote=True)
    status = 'CHECKS PASSED' if result.get('complete') is True and result.get('passed') is True else 'NEEDS ATTENTION'
    rows = ''
    overlap = result.get('host_overlap')
    overlap_section = ''
    if overlap:
        gate = overlap.get('gate')
        gate_text = ''
        if gate:
            minimum = gate['min_host_overlap_rate']
            gate_text = f'<p>Lowest round overlap: {gate["worst_round_rate"]:.2%}.'
            if minimum is not None:
                gate_text += f' Requested minimum in every round: {minimum:.2%}. Gate: {esc(gate["status"])}.'
            else:
                gate_text += ' No minimum requested.'
            gate_text += '</p>'
        overlap_section = (
            f'<h2>Shared host timing</h2><p>{esc(overlap["overlapping_pairs"])}/{esc(overlap["pairs"])} '
            'pairs had overlapping host invocation windows. A shared start barrier does not guarantee '
            'overlap. Host overlap does not prove simultaneous device execution.</p>'
            + gate_text
        )
        attribution = overlap.get('tail_attribution')
        if attribution:
            bucket_rows = []
            labels = attribution.get('buckets') or []
            for name, entry in attribution.get('by_workload', {}).items():
                buckets = entry.get('buckets', {})
                for bucket in labels:
                    stats_row = buckets.get(bucket, {})
                    def ms(key, row=stats_row):
                        value = row.get(key)
                        return '—' if value is None else f'{value:.3f}'
                    bucket_rows.append(
                        f'<tr><td>{esc(name)}</td><td>{esc(bucket)}</td>'
                        f'<td>{esc(stats_row.get("count", 0))}</td>'
                        f'<td>{ms("p50_ms")}</td><td>{ms("p95_ms")}</td></tr>'
                    )
                delta = entry.get('high_vs_low', {})
                def delta_ms(key, row=delta):
                    value = row.get(key)
                    return 'unavailable' if value is None else f'{value:+.3f} ms'
                bucket_rows.append(
                    f'<tr><td>{esc(name)}</td><td>high − low p50/p95</td>'
                    f'<td>{esc(delta.get("high_count", 0))}/{esc(delta.get("low_count", 0))}</td>'
                    f'<td>{delta_ms("p50_delta_ms")}</td><td>{delta_ms("p95_delta_ms")}</td></tr>'
                )
            overlap_section += (
                '<h2>Overlap-Stratified Tail Attribution</h2>'
                '<p>Host-observed concurrency evidence from paired monotonic windows. '
                'Each shared call is bucketed by the fraction of its own duration that '
                'overlapped its peer: 0%, (0%, 50%], or (50%, 100%]. '
                'p50 and p95 use the nearest-rank method. '
                'Deltas compare high-overlap calls ((50%, 100%]) with low-overlap calls (0%); '
                'a missing bucket leaves the delta unavailable. '
                'This is not hardware isolation proof.</p>'
                '<div style="overflow-x:auto"><table><tr><th>Workload</th><th>Overlap bucket</th>'
                '<th>Calls</th><th>p50 ms</th><th>p95 ms</th></tr>'
                + ''.join(bucket_rows) + '</table></div>'
            )
    deadlines = []
    for name, entry in result.get('summary', {}).items():
        rows += f'<tr><td>{esc(name)}</td><td>{entry["solo"]["p95_ms"]:.3f}</td><td>{entry["shared"]["p95_ms"]:.3f}</td><td>{entry["p95_slowdown"]:.2f}×</td><td>{esc(entry["latency_gate"]["status"])}</td></tr>'
        if 'deadline_ms' in entry:
            misses = entry['deadline_misses']
            solo, shared = entry['solo']['count'], entry['shared']['count']
            delta = 100 * (misses['shared'] / shared - misses['solo'] / solo)
            gate = entry.get('deadline_gate', {})
            limit = gate.get('max_deadline_miss_rate')
            gate_label = gate.get('status', 'not_requested')
            if limit is not None:
                gate_label += f' (≤ {100 * limit:g}%)'
            deadlines.append(
                f'<tr><td>{esc(name)}</td><td>{esc(entry["deadline_ms"])} ms</td>'
                f'<td>{misses["solo"]}/{solo}</td><td>{misses["shared"]}/{shared}</td>'
                f'<td>{delta:+.2f} pp</td><td>{esc(gate_label)}</td></tr>'
            )
    deadline_section = ''
    if deadlines:
        deadline_section = (
            '<h2>Deadline misses</h2><p>Calls strictly over the deadline, out of all measured calls. '
            'Change is shared minus solo miss rate in percentage points (pp). '
            'Only workloads with deadlines appear. An optional gate bounds the observed shared miss rate; '
            'without a requested limit, misses remain descriptive. This is not a real-time guarantee.</p>'
            '<div style="overflow-x:auto"><table><tr><th>Workload</th><th>Deadline</th>'
            '<th>Solo misses</th><th>Shared misses</th><th>Change</th><th>Optional shared gate</th></tr>'
            + ''.join(deadlines) + '</table></div>'
        )
    checks = ''.join(f'<li>{esc(c["workload"])} / {esc(c["check"])}: {"PASS" if c["passed"] else "FAIL"}</li>' for c in result.get('checks', []))
    limits = ''.join(f'<li>{esc(x)}</li>' for x in result.get('limitations', []))
    error = f'<p>{esc(result["error"])}</p>' if result.get('error') else ''
    atomic_text(output / 'report.html', f'''<!doctype html><html lang="en"><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>Aether runtime evaluation</title>
<style>body{{font:16px/1.6 system-ui;background:#0d1420;color:#e6ecf5;margin:0}}main{{max-width:1000px;margin:auto;padding:40px 24px}}a{{color:#8edcdb}}h1{{font-size:42px}}td,th{{padding:12px;border-bottom:1px solid #3c5068;text-align:left}}.box{{border:1px solid #3c5068;border-radius:12px;padding:20px;margin:24px 0}}table{{width:100%}}@media print{{body{{background:white;color:black}}}}</style>
<main><p>AETHER / EXTERNAL RUNTIME EVALUATION</p><h1>Two workloads. One CPU device.</h1>
<div class="box"><strong>{status}</strong>{error}<p>Real IREE execution. A passed run means correctness and requested gates passed; it is not proof of speed superiority, future deadline compliance or hardware isolation.</p></div>
<h2>Invocation latency</h2><p>p95 in milliseconds, nearest-rank percentile. Shared / solo ratios above 1 indicate slower observed shared execution. Compare repeated rounds and raw samples before drawing conclusions.</p>
<div style="overflow-x:auto"><table><tr><th>Workload</th><th>Solo p95</th><th>Shared p95</th><th>Ratio</th><th>Optional gate</th></tr>{rows}</table></div>
{overlap_section}
{deadline_section}
<h2>Runtime checks</h2><ul>{checks}</ul><h2>Scope and limitations</h2><ul>{limits}</ul>
<p><strong>Hardware isolation: unsupported. Aether kernel policy enforcement: unsupported.</strong></p>
<h2>Inspect and replay</h2><p><a href="result.json">Result and environment</a> · <a href="scenario.json">Scenario</a> · <a href="samples.json">Raw samples</a> · <a href="artifacts.json">Artifact hashes</a> · <a href="worker.stderr.log">Diagnostics</a></p>
<p>Replay this trusted bundle with <code>aether-eval replay BUNDLE --output NEW_DIRECTORY</code>. Replay executes saved compiled code. Hashes detect changes, not a trusted author.</p></main></html>''')
