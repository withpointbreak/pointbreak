#!/usr/bin/env python3
"""Offline finite-gate selection contract; never acquires a native owner."""
import copy
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import unittest


HERE = Path(__file__).resolve().parent
CASES = json.loads((HERE / 'append-progress-cases.json').read_text())
PYTHON_SCOPE = runpy.run_path(str(HERE / 'append-progress-native.py'))['case_scope']
QUALIFICATION_IDS = {f'S{n:02}' for n in range(1, 28)} | {f'R{n:02}' for n in range(1, 29)}
DIAGNOSTIC = 'session::append_progress::tests::enrollment_controls::enrollment_s18_root_rename_diagnostic'

# Load the actual pure helpers and, for the loading regression, the production
# inventory/selection assignments. Context and the native gate never execute.
POWERSHELL_SCOPE = r'''
$ErrorActionPreference='Stop'
$tokens=$null;$errors=$null
$ast=[System.Management.Automation.Language.Parser]::ParseFile($env:PB_NATIVE_RUNNER,[ref]$tokens,[ref]$errors)
if($errors.Count -ne 0) { throw ($errors|Out-String) }
foreach($name in @('Require','ReadJson','CaseScope')) {
    $nodes=@($ast.EndBlock.Statements|Where-Object {$_ -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $_.Name -ceq $name})
    if($nodes.Count -ne 1) { throw ('missing unique function '+$name) }
    Invoke-Expression $nodes[0].Extent.Text
}
$request=($input|Out-String)|ConvertFrom-Json
if($request.loadInventory) {
    $cfg=@{source=$env:PB_NATIVE_SOURCE}
    foreach($name in @('cases','scope')) {
        $nodes=@($ast.EndBlock.Statements|Where-Object {
            $_ -is [System.Management.Automation.Language.AssignmentStatementAst] -and
            $_.Left -is [System.Management.Automation.Language.VariableExpressionAst] -and
            $_.Left.VariablePath.UserPath -ceq $name
        })
        if($nodes.Count -ne 1) { throw ('missing unique assignment '+$name) }
        Invoke-Expression $nodes[0].Extent.Text
    }
} else {
    $cases=$request.cases
    $scope=CaseScope $cases $request.host
}
@{selected=$scope.selected;discovery=$scope.discovery;inventoryCount=$cases.Count}|ConvertTo-Json -Depth 8 -Compress
'''


def powershell_scope(request):
    executable = os.environ.get('POINTBREAK_SELFTEST_POWERSHELL')
    if executable is None and sys.platform == 'win32':
        executable = str(Path(os.environ.get('SystemRoot', r'C:\Windows')) /
                         'System32/WindowsPowerShell/v1.0/powershell.exe')
    if executable is None:
        executable = shutil.which('pwsh')
    if executable is None:
        raise unittest.SkipTest('pwsh unavailable; PowerShell selection not exercised')
    result = subprocess.run(
        [executable, '-NoLogo', '-NoProfile', '-NonInteractive', '-Command', POWERSHELL_SCOPE],
        input=json.dumps(request), text=True, capture_output=True,
        env={**os.environ, 'PB_NATIVE_RUNNER': str(HERE / 'append-progress-native.ps1'),
             'PB_NATIVE_SOURCE': str(HERE.parent)},
        timeout=15,
    )
    if result.returncode:
        raise RuntimeError(result.stderr)
    return json.loads(result.stdout)


def scope(implementation, cases, host):
    if implementation == 'python':
        selected, discovery = PYTHON_SCOPE(cases, host)
        return selected, dict(discovery)
    value = powershell_scope({'cases': cases, 'host': host})
    return value['selected'], {c['name']: c['ignored'] for c in value['discovery']}


class FiniteScope(unittest.TestCase):
    def test_production_powershell_loads_inventory_before_selection(self):
        value = powershell_scope({'loadInventory': True})
        self.assertEqual(value['inventoryCount'], 56)
        self.assertEqual(len(value['discovery']), 54)
        self.assertEqual(len(value['selected']), 52)
        self.assertEqual({c['id'] for c in value['selected']}, QUALIFICATION_IDS - {'S20', 'R02', 'R04'})
        self.assertEqual(sum(c['windows'] for c in value['selected']), 174)

    def test_exact_qualification_membership_and_fixture_counts(self):
        self.assertEqual({c['id'] for c in CASES}, QUALIFICATION_IDS | {'S18-DIAGNOSTIC'})
        for implementation in ('python', 'powershell'):
            for host, omitted, roots in (
                ('macos', {'S24', 'R04'}, 175),
                ('windows', {'S20', 'R02', 'R04'}, 174),
            ):
                with self.subTest(implementation=implementation, host=host):
                    selected, _ = scope(implementation, CASES, host)
                    self.assertEqual({c['id'] for c in selected}, QUALIFICATION_IDS - omitted)
                    self.assertEqual(sum(c[host] for c in selected), roots)

    def test_discovery_keeps_platform_membership_and_ignore_bits(self):
        by_id = {c['id']: c['name'] for c in CASES}
        self.assertEqual(by_id['S18-DIAGNOSTIC'], DIAGNOSTIC)
        for implementation in ('python', 'powershell'):
            for host, omitted, ignored in (
                ('macos', {'S24', 'S18-DIAGNOSTIC'}, {'S20', 'R04'}),
                ('windows', {'S20', 'R02'}, (QUALIFICATION_IDS | {'S18-DIAGNOSTIC'}) - {'S20', 'R02', 'S01', 'S21', 'S23'}),
            ):
                with self.subTest(implementation=implementation, host=host):
                    _, discovery = scope(implementation, CASES, host)
                    self.assertEqual(set(discovery), {name for ident, name in by_id.items() if ident not in omitted})
                    self.assertEqual({name for name, value in discovery.items() if value}, {by_id[ident] for ident in ignored})

    def test_missing_unknown_and_malformed_classification_refuse(self):
        for implementation in ('python', 'powershell'):
            for value in (None, False, 1, [], 'Diagnostic', 'unknown'):
                with self.subTest(implementation=implementation, value=value):
                    cases = copy.deepcopy(CASES)
                    if value is None:
                        cases[0].pop('classification')
                    else:
                        cases[0]['classification'] = value
                    with self.assertRaisesRegex(RuntimeError, 'case classification'):
                        scope(implementation, cases, 'windows')

    def test_original_s18_cannot_be_reclassified_or_diagnostic_promoted(self):
        for implementation in ('python', 'powershell'):
            for ident, classification in (('S18', 'diagnostic'), ('S18-DIAGNOSTIC', 'qualification')):
                with self.subTest(implementation=implementation, ident=ident):
                    cases = copy.deepcopy(CASES)
                    next(c for c in cases if c['id'] == ident)['classification'] = classification
                    with self.assertRaisesRegex(RuntimeError, 'diagnostic classification'):
                        scope(implementation, cases, 'windows')


if __name__ == '__main__':
    unittest.main()
