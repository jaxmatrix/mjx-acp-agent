import json
import sqlite3
import tempfile
import unittest
from contextlib import closing
from pathlib import Path

from outcome_report import parse_args, report


def open_test_db(path, schema_sql):
    # Disposable fixture DBs on slow/NTFS TMPDIR do not need per-statement fsync.
    db = sqlite3.connect(path)
    db.execute('PRAGMA synchronous=OFF')
    db.executescript(f'BEGIN;\n{schema_sql}\nCOMMIT;')
    return db


class ReportTest(unittest.TestCase):
    def test_class_is_chosen_only_at_start_and_missing_labels_do_not_inflate_totals(self):
        from outcome_report import snapshot
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'classes.db'
            with closing(open_test_db(path, '''PRAGMA user_version=6;
                CREATE TABLE workflow_events(owner,bot,project,task,sequence,recorded_at,state);''')) as db:
                key = ('alice', 'reviewer', 'project', 'audit')
                for i, label in enumerate(['audit.v1', 'audit.v1', None, 'bad canary', 'x\x00canary', 'x'*65]):
                    for offset, phase in enumerate(['running', 'failed' if i else 'complete']):
                        state = dict(phase=phase, position=0, task_class='late-canary' if offset else label)
                        db.execute('INSERT INTO workflow_events VALUES (?,?,?,?,?,?,?)',
                                   (*key, 2*i + offset + 1, 42, json.dumps(state)))
                db.commit()
            result = report(path, key)
            self.assertEqual(result['samples'], 6)
            self.assertIn('by_task_class', result)
            groups = {g['task_class']: g for g in result['by_task_class']}
            self.assertEqual(set(groups), {'audit.v1', None})
            self.assertEqual(groups['audit.v1']['pass_rate'], 0.5)
            self.assertEqual(groups[None]['samples'], 4)
            self.assertNotIn('by_attribution', result)
            self.assertNotIn('canary', repr(snapshot(path, key)))

    def test_historical_pins_do_not_multiply_runs_or_use_latest_definition(self):
        from outcome_report import snapshot
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'history.db'
            with closing(open_test_db(path, '''PRAGMA user_version=8;
                CREATE TABLE workflow_events(owner,bot,project,task,sequence,recorded_at,state);
                CREATE TABLE recall_counts(owner,bot,project,task,failures,timeouts);
                CREATE TABLE checkpoint_events(owner,bot,project,task,event,correction);
                CREATE TABLE bot_revisions(owner,project,bot,revision,archived,definition,
                    PRIMARY KEY(owner,project,bot,revision));''')) as db:
                key = ('alice', 'reviewer', 'project', 'audit')
                pins = [dict(name=name, version='1', digest=letter * 64)
                        for name, letter in [('base', 'a'), ('review', 'b')]]
                for owner, project, bot, revision in [('alice', 'project', 'reviewer', 1),
                        ('alice', 'project', 'reviewer', 2), ('other', 'project', 'reviewer', 1),
                        ('alice', 'other', 'reviewer', 1), ('alice', 'project', 'other', 1)]:
                    selected = pins if (owner, bot, project, revision) == (*key[:3], 1) else [
                        dict(name='wrong-canary', version=None, digest='c' * 64)]
                    body = dict(instructions='secret-canary', skills=dict(pins=selected))
                    db.execute('INSERT INTO bot_revisions VALUES (?,?,?,?,0,?)',
                               (owner, project, bot, revision, json.dumps(body)))
                for n, (agent, rev, end) in enumerate([('mock', 1, 'complete'), ('mock', 1, 'failed'),
                        ('alternate', 1, 'cancelled'), ('mock', 9, 'failed'), (None, None, 'complete')]):
                    for offset, phase in enumerate(['running', end]):
                        state = dict(phase=phase, position=0, reason='secret-canary',
                                     task_class='audit.v1' if n in (0, 2, 4) else None)
                        if agent and not offset:
                            state['attribution'] = dict(agent=agent, bot='reviewer', revision=rev)
                        db.execute('INSERT INTO workflow_events VALUES (?,?,?,?,?,?,?)',
                                   (*key, 2*n + offset + 1, 42, json.dumps(state)))
                lesson = dict(skill='review', version=1, digest='d' * 64)
                for seq, phase in [(11, 'running'), (12, 'complete')]:
                    state = dict(phase=phase, attribution=dict(agent='mock', bot='reviewer', revision=1,
                                 lesson={**lesson, 'addition': 'private-canary'}))
                    db.execute('INSERT INTO workflow_events VALUES (?,?,?,?,?,?,?)', (*key, seq, 42, json.dumps(state)))
                db.commit()
            result = report(path, key)
            self.assertEqual(result['evidence_kind'], 'observational')
            self.assertEqual(result['samples'], 6)
            self.assertEqual(result['cancelled'], 1)
            self.assertEqual(result['interrupted'], 0)
            self.assertEqual(result['unknown'], 0)
            self.assertEqual(result['pass_rate_status'], 'computed')
            self.assertIn('by_attribution', result)
            classes = result['by_task_class']
            self.assertEqual({g['task_class']: g['samples'] for g in classes}, {'audit.v1': 3, None: 3})
            self.assertTrue(all('agent' not in g and 'corrections' not in g for g in classes))
            self.assertTrue(all('task_class' not in g for g in result['by_attribution']))
            enhanced = [g for g in result['by_attribution'] if g.get('lesson')]
            self.assertEqual(len(enhanced), 1)
            self.assertEqual(enhanced[0]['lesson'], lesson)
            self.assertEqual(enhanced[0]['verified_passes'], 1)
            self.assertEqual(enhanced[0]['pass_rate_status'], 'computed')
            self.assertEqual(enhanced[0]['skills'][1]['digest'], lesson['digest'])
            groups = {(g['agent'], g['revision']): g for g in result['by_attribution'] if not g.get('lesson')}
            self.assertEqual(sum(g['samples'] for g in groups.values()), 5)
            self.assertEqual(groups['mock', 1]['skills'], pins)
            self.assertEqual(groups['mock', 1]['pass_rate'], 0.5)
            self.assertEqual(groups['mock', 1]['pass_rate_status'], 'computed')
            self.assertIsNone(groups['alternate', 1]['pass_rate'])
            self.assertEqual(groups['alternate', 1]['cancelled'], 1)
            self.assertEqual(groups['alternate', 1]['unknown'], 0)
            self.assertEqual(groups['alternate', 1]['pass_rate_status'], 'not enough evidence')
            self.assertIsNone(groups['mock', 9]['skills'])
            self.assertEqual(groups[None, None]['verified_passes'], 1)
            self.assertNotIn('canary', repr(snapshot(path, key)))
            self.assertNotIn('canary', json.dumps(result))

    def test_only_explicit_committed_corrections_count(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'corrections.db'
            with closing(open_test_db(path, '''PRAGMA user_version=8;
                CREATE TABLE workflow_events(owner,bot,project,task,sequence,recorded_at,state);
                CREATE TABLE recall_counts(owner,bot,project,task,failures,timeouts);
                CREATE TABLE checkpoint_events(owner,bot,project,task,event,correction,
                    PRIMARY KEY(owner,bot,project,task,event));''')) as db:
                key = ('alice', 'reviewer', 'project', 'audit')
                insert = 'INSERT OR IGNORE INTO checkpoint_events VALUES (?,?,?,?,?,?)'
                for event, flag in [('initial', 0), ('edit', 0), ('fix', 1), ('fix', 1)]:
                    db.execute(insert, (*key, event, flag))
                for i in range(len(key)):
                    other = list(key)
                    other[i] = 'foreign'
                    db.execute(insert, (*other, 'fix', 1))
                db.execute('PRAGMA user_version=12')
                db.commit()
                db.execute(insert, (*key, 'pending', 1))
                self.assertEqual(report(path, key)['corrections'], 1)

    def test_recall_counts_are_task_scoped_and_independent_of_runs(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'recall.db'
            with closing(open_test_db(path, '''PRAGMA user_version=7;
                CREATE TABLE workflow_events(owner,bot,project,task,sequence,recorded_at,state);
                CREATE TABLE recall_counts(owner,bot,project,task,failures,timeouts,
                    PRIMARY KEY(owner,bot,project,task));''')) as db:
                key = ('alice', 'reviewer', 'project', 'audit')
                db.execute('INSERT INTO recall_counts VALUES (?,?,?,?,3,1)', key)
                for i in range(len(key)):
                    other = list(key)
                    other[i] = 'foreign'
                    db.execute('INSERT INTO recall_counts VALUES (?,?,?,?,99,99)', other)
                db.commit()
                db.execute('UPDATE recall_counts SET failures=20')
                result = report(path, key)
                self.assertEqual(result['samples'], 0)
                self.assertEqual(result['recall_failures'], 3)
                self.assertEqual(result['recall_timeouts'], 1)
                self.assertEqual(report(path, (*key[:3], 'empty'))['recall_failures'], 0)

    def test_failed_reverification_and_recovery_are_distinct(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'retry.db'
            with closing(open_test_db(path, '''PRAGMA user_version=6;
                CREATE TABLE workflow_events(owner,bot,project,task,sequence,recorded_at,state,
                    PRIMARY KEY(owner,bot,project,task,sequence));''')) as db:
                key = ('alice', 'reviewer', 'project', 'audit')
                events = [('running', None), ('awaiting_evidence', None),
                          ('blocked', 'fail'), ('blocked', 'fail'), ('blocked', None),
                          ('awaiting_approval', 'pass'), ('verified', 'pass'),
                          ('blocked', 'pass'), ('cancelled', 'pass'),
                          ('running', None), ('awaiting_evidence', None), ('blocked', 'fail'),
                          ('blocked', 'unknown'), ('failed', 'unknown')]
                for seq, (phase, verdict) in enumerate(events, 1):
                    evidence = {'verdict': verdict, 'verifier': 'private-canary'} if verdict else None
                    state = json.dumps(dict(phase=phase, evidence=evidence))
                    db.execute('INSERT INTO workflow_events VALUES (?,?,?,?,?,?,?)', (*key, seq, 42, state))
                db.commit()
            result = report(path, key)
            self.assertEqual(result['verification_retries'], 3)
            self.assertEqual(result['verification_recoveries'], 1)
            self.assertEqual(result['verified_passes'], 0)
            self.assertEqual(result['cancelled'], 1)
            self.assertEqual(result['interrupted'], 0)
            self.assertEqual(result['unknown'], 0)
            self.assertEqual(result['failures'], 1)
            self.assertEqual(result['pass_rate'], 0.0)
            self.assertEqual(result['pass_rate_status'], 'computed')

    def test_scoped_runs_not_transitions(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'snapshot #1.db'
            with closing(open_test_db(path, '''PRAGMA user_version=6;
                CREATE TABLE workflow_events(owner,bot,project,task,sequence,recorded_at,state,
                    PRIMARY KEY(owner,bot,project,task,sequence));''')) as db:
                key = ('alice', 'reviewer', 'project', 'audit')
                def event(scope, seq, phase, position=0):
                    state = json.dumps(dict(phase=phase, position=position, reason='private-canary'))
                    db.execute('INSERT INTO workflow_events VALUES (?,?,?,?,?,?,?)', (*scope, seq, 42, state))
                for i in range(len(key)):
                    other = list(key)
                    other[i] = 'foreign'
                    event(other, 1, 'running')
                    event(other, 2, 'failed')
                for seq, phase in enumerate(['running', 'failed', 'running', 'awaiting_evidence',
                                             'blocked', 'verified'], 1):
                    event(key, seq, phase)
                event(key, 7, 'running', 1)
                event(key, 8, 'verified', 1)
                event(key, 9, 'complete', 1)
                event(key, 10, 'running')
                event(key, 11, 'awaiting_evidence')
                db.commit()
                event(key, 12, 'failed')  # Uncommitted changes must stay invisible.
                result = report(path, key)
                self.assertEqual(result, dict(evidence_kind='observational',
                                              samples=3, verified_passes=1, failures=1,
                                              cancelled=0, interrupted=0, unknown=1,
                                              verification_retries=1,
                                              verification_recoveries=1, pass_rate=0.5,
                                              pass_rate_status='computed'))
                self.assertEqual(result, report(path, key))
                self.assertNotIn('private-canary', json.dumps(result))
                empty = report(path, (*key[:3], 'missing'))
                self.assertEqual(empty['evidence_kind'], 'observational')
                self.assertEqual(empty['samples'], 0)
                self.assertIsNone(empty['pass_rate'])
                self.assertEqual(empty['pass_rate_status'], 'not enough evidence')

    def test_cancelled_interrupted_and_unknown_are_separated_and_zero_denominator_labelled(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'phases.db'
            with closing(open_test_db(path, '''PRAGMA user_version=6;
                CREATE TABLE workflow_events(owner,bot,project,task,sequence,recorded_at,state,
                    PRIMARY KEY(owner,bot,project,task,sequence));''')) as db:
                key = ('alice', 'reviewer', 'project', 'audit')
                # Three undecided runs: cancelled, interrupted, and awaiting_evidence (unknown).
                runs = [
                    ('cancelled', 'c.v1'),
                    ('interrupted', 'i.v1'),
                    ('awaiting_evidence', 'u.v1'),
                    ('bogus_phase', 'u.v1'),
                ]
                seq = 0
                for end_phase, label in runs:
                    seq += 1
                    db.execute('INSERT INTO workflow_events VALUES (?,?,?,?,?,?,?)',
                               (*key, seq, 42, json.dumps(dict(phase='running', position=0, task_class=label))))
                    seq += 1
                    db.execute('INSERT INTO workflow_events VALUES (?,?,?,?,?,?,?)',
                               (*key, seq, 42, json.dumps(dict(phase=end_phase, position=0))))
                db.commit()
            result = report(path, key)
            self.assertEqual(result['evidence_kind'], 'observational')
            self.assertEqual(result['samples'], 4)
            self.assertEqual(result['verified_passes'], 0)
            self.assertEqual(result['failures'], 0)
            self.assertEqual(result['cancelled'], 1)
            self.assertEqual(result['interrupted'], 1)
            self.assertEqual(result['unknown'], 2)
            self.assertIsNone(result['pass_rate'])
            self.assertEqual(result['pass_rate_status'], 'not enough evidence')
            by_class = {g['task_class']: g for g in result['by_task_class']}
            self.assertEqual(by_class['c.v1']['cancelled'], 1)
            self.assertEqual(by_class['c.v1']['interrupted'], 0)
            self.assertEqual(by_class['c.v1']['unknown'], 0)
            self.assertEqual(by_class['c.v1']['pass_rate_status'], 'not enough evidence')
            self.assertEqual(by_class['i.v1']['interrupted'], 1)
            self.assertEqual(by_class['i.v1']['cancelled'], 0)
            self.assertEqual(by_class['i.v1']['unknown'], 0)
            self.assertEqual(by_class['u.v1']['unknown'], 2)

    def test_filters_apply_after_run_grouping_and_preserve_retries_and_recoveries(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'filters.db'
            with closing(open_test_db(path, '''PRAGMA user_version=8;
                CREATE TABLE workflow_events(owner,bot,project,task,sequence,recorded_at,state,
                    PRIMARY KEY(owner,bot,project,task,sequence));
                CREATE TABLE recall_counts(owner,bot,project,task,failures,timeouts);
                CREATE TABLE checkpoint_events(owner,bot,project,task,event,correction);
                CREATE TABLE bot_revisions(owner,project,bot,revision,archived,definition,
                    PRIMARY KEY(owner,project,bot,revision));''')) as db:
                key = ('alice', 'reviewer', 'project', 'audit')
                for rev in (1, 2):
                    db.execute('INSERT INTO bot_revisions VALUES (?,?,?,?,0,?)',
                               ('alice', 'project', 'reviewer', rev, json.dumps(dict(skills=dict(pins=[])))))
                # Run 1: mock rev 1, audit.v1 -> blocked -> retry (blocked w/ evidence) -> verified -> complete
                # Run 2: mock rev 2, audit.v1 -> failed
                # Run 3: other rev 1, triage.v1 -> blocked -> verified -> complete
                seq = 0
                def add(state):
                    nonlocal seq
                    seq += 1
                    db.execute('INSERT INTO workflow_events VALUES (?,?,?,?,?,?,?)',
                               (*key, seq, 42, json.dumps(state)))

                add(dict(phase='running', position=0, task_class='audit.v1',
                         attribution=dict(agent='mock', bot='reviewer', revision=1)))
                add(dict(phase='blocked', position=0, evidence=dict(verdict='fail')))
                add(dict(phase='blocked', position=0, evidence=dict(verdict='fail')))
                add(dict(phase='verified', position=0, evidence=dict(verdict='pass')))
                add(dict(phase='complete', position=0))

                add(dict(phase='running', position=0, task_class='audit.v1',
                         attribution=dict(agent='mock', bot='reviewer', revision=2)))
                add(dict(phase='failed', position=0))

                add(dict(phase='running', position=0, task_class='triage.v1',
                         attribution=dict(agent='other', bot='reviewer', revision=1)))
                add(dict(phase='blocked', position=0, evidence=dict(verdict='fail')))
                add(dict(phase='verified', position=0, evidence=dict(verdict='pass')))
                add(dict(phase='complete', position=0))
                db.commit()

            by_class = report(path, key, task_class='audit.v1')
            self.assertEqual(by_class['samples'], 2)
            self.assertEqual(by_class['verified_passes'], 1)
            self.assertEqual(by_class['failures'], 1)
            self.assertEqual(by_class['verification_retries'], 2)
            self.assertEqual(by_class['verification_recoveries'], 1)
            self.assertEqual(by_class['pass_rate'], 0.5)

            by_agent_rev = report(path, key, agent='mock', revision=1)
            self.assertEqual(by_agent_rev['samples'], 1)
            self.assertEqual(by_agent_rev['verified_passes'], 1)
            self.assertEqual(by_agent_rev['verification_retries'], 2)
            self.assertEqual(by_agent_rev['verification_recoveries'], 1)
            self.assertEqual(by_agent_rev['pass_rate'], 1.0)

            by_rev = report(path, key, revision=1)
            self.assertEqual(by_rev['samples'], 2)
            self.assertEqual(by_rev['verified_passes'], 2)
            self.assertEqual(by_rev['verification_retries'], 3)
            self.assertEqual(by_rev['verification_recoveries'], 2)

            empty = report(path, key, task_class='missing.v1')
            self.assertEqual(empty['samples'], 0)
            self.assertIsNone(empty['pass_rate'])
            self.assertEqual(empty['pass_rate_status'], 'not enough evidence')
            self.assertNotIn('by_task_class', empty)
            self.assertNotIn('by_attribution', empty)

    def test_all_tasks_aggregates_scope_without_cross_task_bleed_or_foreign_leakage(self):
        from outcome_report import snapshot
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'multi.db'
            with closing(open_test_db(path, '''PRAGMA user_version=8;
                CREATE TABLE workflow_events(owner,bot,project,task,sequence,recorded_at,state,
                    PRIMARY KEY(owner,bot,project,task,sequence));
                CREATE TABLE recall_counts(owner,bot,project,task,failures,timeouts,
                    PRIMARY KEY(owner,bot,project,task));
                CREATE TABLE checkpoint_events(owner,bot,project,task,event,correction,
                    PRIMARY KEY(owner,bot,project,task,event));
                CREATE TABLE bot_revisions(owner,project,bot,revision,archived,definition,
                    PRIMARY KEY(owner,project,bot,revision));''')) as db:
                scope = ('alice', 'reviewer', 'project')
                db.execute('INSERT INTO bot_revisions VALUES (?,?,?,?,0,?)',
                           ('alice', 'project', 'reviewer', 1,
                            json.dumps(dict(instructions='secret-canary', skills=dict(pins=[])))))
                # Task A ends in 'blocked' at seq 2 (interleaved sequence numbers with Task B!).
                for seq, phase in [(1, 'running'), (2, 'blocked')]:
                    state = dict(phase=phase, position=0, reason='secret-canary', task_class='audit.v1',
                                 attribution=dict(agent='mock', bot='reviewer', revision=1))
                    db.execute('INSERT INTO workflow_events VALUES (?,?,?,?,?,?,?)',
                               (*scope, 'task-a', seq, 42, json.dumps(state)))
                # Task B starts with an orphaned 'verified' event at seq 1 (must NOT see Task A's
                # 'blocked' as prior!) then a normal complete run at seq 2-3.
                db.execute('INSERT INTO workflow_events VALUES (?,?,?,?,?,?,?)',
                           (*scope, 'task-b', 1, 42, json.dumps(dict(phase='verified', position=0))))
                for seq, phase in [(2, 'running'), (3, 'complete')]:
                    state = dict(phase=phase, position=0, task_class='audit.v1',
                                 attribution=dict(agent='mock', bot='reviewer', revision=1))
                    db.execute('INSERT INTO workflow_events VALUES (?,?,?,?,?,?,?)',
                               (*scope, 'task-b', seq, 42, json.dumps(state)))
                # Task C has an interrupted run and a cancelled run.
                for seq, phase in [(1, 'running'), (2, 'interrupted'), (3, 'running'), (4, 'cancelled')]:
                    db.execute('INSERT INTO workflow_events VALUES (?,?,?,?,?,?,?)',
                               (*scope, 'task-c', seq, 42, json.dumps(dict(phase=phase, position=0))))

                # Recall counts and corrections across in-scope tasks.
                db.execute('INSERT INTO recall_counts VALUES (?,?,?,?,2,1)', (*scope, 'task-a'))
                db.execute('INSERT INTO recall_counts VALUES (?,?,?,?,5,3)', (*scope, 'task-b'))
                db.execute('INSERT INTO checkpoint_events VALUES (?,?,?,?,?,1)', (*scope, 'task-a', 'e1'))
                db.execute('INSERT INTO checkpoint_events VALUES (?,?,?,?,?,0)', (*scope, 'task-a', 'e2'))
                db.execute('INSERT INTO checkpoint_events VALUES (?,?,?,?,?,1)', (*scope, 'task-b', 'e1'))

                # Foreign scopes (other owner, bot, project) with canaries must be completely excluded.
                for foreign in [('bob', 'reviewer', 'project'),
                                ('alice', 'other-bot', 'project'),
                                ('alice', 'reviewer', 'other-project')]:
                    db.execute('INSERT INTO workflow_events VALUES (?,?,?,?,?,?,?)',
                               (*foreign, 'foreign-canary', 1, 42, json.dumps(dict(phase='running', position=0,
                                task_class='foreign.v1'))))
                    db.execute('INSERT INTO workflow_events VALUES (?,?,?,?,?,?,?)',
                               (*foreign, 'foreign-canary', 2, 42, json.dumps(dict(phase='failed', position=0))))
                    db.execute('INSERT INTO recall_counts VALUES (?,?,?,?,99,99)', (*foreign, 'foreign-canary'))
                    db.execute('INSERT INTO checkpoint_events VALUES (?,?,?,?,?,1)', (*foreign, 'foreign-canary', 'e1'))
                db.commit()

            result = report(path, scope)
            self.assertEqual(result['evidence_kind'], 'observational')
            # Task A: 1 run (blocked -> unknown)
            # Task B: 1 orphaned run (verified -> unknown) + 1 complete run
            # Task C: 1 interrupted + 1 cancelled
            self.assertEqual(result['samples'], 5)
            self.assertEqual(result['verified_passes'], 1)
            self.assertEqual(result['failures'], 0)
            self.assertEqual(result['cancelled'], 1)
            self.assertEqual(result['interrupted'], 1)
            self.assertEqual(result['unknown'], 2)
            # Crucially, Task B's seq 1 'verified' MUST NOT count as a recovery from Task A's 'blocked'.
            self.assertEqual(result['verification_retries'], 0)
            self.assertEqual(result['verification_recoveries'], 0)
            self.assertEqual(result['pass_rate'], 1.0)
            self.assertEqual(result['pass_rate_status'], 'computed')
            self.assertEqual(result['recall_failures'], 7)
            self.assertEqual(result['recall_timeouts'], 4)
            self.assertEqual(result['corrections'], 2)
            self.assertNotIn('canary', repr(snapshot(path, scope)))
            self.assertNotIn('canary', json.dumps(result))
            self.assertNotIn('task-a', repr(snapshot(path, scope)))

            # Filtering combined with --all-tasks.
            filtered = report(path, scope, task_class='audit.v1', agent='mock', revision=1)
            self.assertEqual(filtered['samples'], 2)
            self.assertEqual(filtered['verified_passes'], 1)
            self.assertEqual(filtered['unknown'], 1)
            self.assertEqual(filtered['recall_failures'], 7)
            self.assertEqual(filtered['corrections'], 2)

    def test_cli_parse_args_backwards_compatibility_and_validation(self):
        args = parse_args(['db.sqlite', 'alice', 'reviewer', 'project', 'audit'])
        self.assertEqual((args.owner, args.bot, args.project, args.task),
                         ('alice', 'reviewer', 'project', 'audit'))
        self.assertFalse(args.all_tasks)
        self.assertIsNone(args.task_class)
        self.assertIsNone(args.agent)
        self.assertIsNone(args.revision)

        args = parse_args(['db.sqlite', 'alice', 'reviewer', 'project', '--all-tasks',
                           '--task-class', 'audit.v1', '--agent', 'mock', '--revision', '2'])
        self.assertTrue(args.all_tasks)
        self.assertIsNone(args.task)
        self.assertEqual(args.task_class, 'audit.v1')
        self.assertEqual(args.agent, 'mock')
        self.assertEqual(args.revision, 2)

        # Missing both TASK and --all-tasks.
        with self.assertRaises(SystemExit):
            parse_args(['db.sqlite', 'alice', 'reviewer', 'project'])
        # Passing both TASK and --all-tasks.
        with self.assertRaises(SystemExit):
            parse_args(['db.sqlite', 'alice', 'reviewer', 'project', 'audit', '--all-tasks'])
        # Non-positive revision.
        with self.assertRaises(SystemExit):
            parse_args(['db.sqlite', 'alice', 'reviewer', 'project', 'audit', '--revision', '0'])


if __name__ == '__main__':
    unittest.main()
