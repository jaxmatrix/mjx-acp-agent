# /// script
# requires-python = ">=3.11"
# dependencies = ["duckdb==2.0.1"]
# ///
"""Offline operator report; never attach the task database to DuckDB."""
import argparse
import json
import sqlite3
from contextlib import closing
from pathlib import Path

import duckdb


def _normalize_scope(scope):
    scope = tuple(scope)
    if len(scope) == 3:
        owner, bot, project = scope
        task = None
    elif len(scope) == 4:
        owner, bot, project, task = scope
    else:
        raise ValueError('Scope must be (owner, bot, project) or (owner, bot, project, task)')
    return owner, bot, project, task


def historical_skills(db, scope, revisions):
    if not revisions:
        return {}
    owner, bot, project, _ = _normalize_scope(scope)
    # Resolve each referenced revision once, not once per event or skill.
    pins = {}
    rows = db.execute('''
        SELECT b.revision, p.key, json_extract(p.value, '$.name'),
               json_extract(p.value, '$.version'), json_extract(p.value, '$.digest')
        FROM bot_revisions b LEFT JOIN json_each(b.definition, '$.skills.pins') p ON true
        WHERE b.owner=? AND b.bot=? AND b.project=? AND b.archived=0
          AND b.revision IN (SELECT value FROM json_each(?))
        ORDER BY b.revision, p.key LIMIT 100001
    ''', (owner, bot, project, json.dumps(sorted(revisions))))
    for n, (revision, index, name, version, digest) in enumerate(rows):
        if n >= 100000:
            raise ValueError('Skill snapshot exceeds limit; refusing partial locks')
        items = pins.setdefault(revision, [])
        if index is not None:
            items.append(dict(name=name, version=version, digest=digest))
    return pins


def snapshot(path, scope):
    owner, bot, project, task = _normalize_scope(scope)
    where_sql = 'owner=? AND bot=? AND project=?'
    where_params = (owner, bot, project)
    order_sql = 'task, sequence'
    if task is not None:
        where_sql += ' AND task=?'
        where_params += (task,)
        order_sql = 'sequence'
    # Only projected metadata leaves SQLite, never a stage or bot definition.
    with closing(sqlite3.connect(path.resolve().as_uri() + '?mode=ro', uri=True, timeout=1)) as db:
        db.execute('BEGIN')
        version, = db.execute('PRAGMA user_version').fetchone()
        if version not in (6, 7, 8, 9, 10, 11, 12):
            raise ValueError('Expected MJX task schema 6 through 12')
        rows = db.execute(f'''
            SELECT task, sequence, coalesce(json_extract(state, '$.position'), 0),
                   json_type(state, '$.evidence') IS 'object',
                   CASE WHEN json_extract(state, '$.phase') IN
                     ('running','verified','awaiting_approval','complete','failed','blocked','cancelled','interrupted')
                     THEN json_extract(state, '$.phase') ELSE 'unknown' END,
                   CASE WHEN json_extract(state, '$.attribution.bot')=bot
                        AND json_extract(state, '$.phase')='running'
                        AND coalesce(json_extract(state, '$.position'), 0)=0
                        AND json_type(state, '$.attribution.revision')='integer'
                        AND json_extract(state, '$.attribution.revision')>0
                        AND json_type(state, '$.attribution.agent')='text'
                        AND length(json_extract(state, '$.attribution.agent')) BETWEEN 1 AND 128
                        AND json_extract(state, '$.attribution.agent') NOT GLOB '*[^a-zA-Z0-9._-]*'
                     THEN json_extract(state, '$.attribution.agent') END AS agent,
                   json_extract(state, '$.attribution.revision') AS rev,
                   CASE WHEN json_type(state, '$.attribution.lesson')='object' THEN
                     json_object('skill',json_extract(state,'$.attribution.lesson.skill'),
                                 'version',json_extract(state,'$.attribution.lesson.version'),
                                 'digest',json_extract(state,'$.attribution.lesson.digest')) END,
                   CASE WHEN json_extract(state, '$.phase')='running'
                        AND coalesce(json_extract(state, '$.position'), 0)=0
                        AND json_type(state, '$.task_class')='text'
                        AND length(json_extract(state, '$.task_class')) BETWEEN 1 AND 64
                        AND instr(json_extract(state, '$.task_class'), char(0))=0
                        AND json_extract(state, '$.task_class') NOT GLOB '*[^a-zA-Z0-9._-]*'
                     THEN json_extract(state, '$.task_class') END
            FROM workflow_events WHERE {where_sql}
            ORDER BY {order_sql} LIMIT 100001
        ''', where_params).fetchall()
        if len(rows) > 100000:
            raise ValueError('Snapshot exceeds 100000 events; refusing partial totals')
        task_ids = {}
        projected = []
        for task_name, seq, pos, has_evidence, phase, agent, rev, lesson_raw, task_class in rows:
            if type(pos) is not int or not 0 <= pos < 32:
                raise ValueError('Invalid stage position')
            task_id = task_ids.setdefault(task_name, len(task_ids))
            if not agent:
                rev, lesson_raw = None, None
            projected.append((task_id, seq, pos, has_evidence, phase, agent, rev, lesson_raw, task_class))
        pins = historical_skills(db, (owner, bot, project, task),
                                 {row[6] for row in projected if row[6] is not None})
        for _, _, _, _, _, _, revision, raw, _ in projected:
            if raw is None:
                continue
            lesson = json.loads(raw)
            digest = lesson['digest']
            if (type(lesson['version']) is not int or lesson['version'] < 1
                    or not isinstance(digest, str) or len(digest) != 64
                    or any(c not in '0123456789abcdef' for c in digest)
                    or not any(p['name'] == lesson['skill'] for p in pins.get(revision, []))):
                raise ValueError('Invalid historical lesson pin')
        counts = {}
        if version >= 7:
            failures, timeouts = db.execute(f'''
                SELECT coalesce(sum(failures), 0), coalesce(sum(timeouts), 0)
                FROM recall_counts WHERE {where_sql}
            ''', where_params).fetchone()
            counts = dict(recall_failures=failures, recall_timeouts=timeouts)
        if version >= 8:
            counts['corrections'], = db.execute(f'''
                SELECT count(*) FROM checkpoint_events
                WHERE {where_sql} AND correction=1
            ''', where_params).fetchone()
        return projected, counts, pins


def report(path, scope, *, task_class=None, agent=None, revision=None):
    filters, params = [], []
    if task_class is not None:
        filters.append('task_class = ?')
        params.append(task_class)
    if agent is not None:
        filters.append('agent = ?')
        params.append(agent)
    if revision is not None:
        if type(revision) is not int or revision < 1:
            raise ValueError('revision must be a positive integer')
        filters.append('revision = ?')
        params.append(revision)
    where_clause = f"WHERE {' AND '.join(filters)}" if filters else ''

    rows, counts, pins = snapshot(path, scope)
    with duckdb.connect(':memory:', config={'enable_external_access': 'false', 'threads': '1'}) as db:
        db.execute('''CREATE TABLE events(task_id INTEGER, seq BIGINT, pos INTEGER, has_evidence BOOLEAN,
                      phase VARCHAR, agent VARCHAR, revision BIGINT, lesson VARCHAR, task_class VARCHAR)''')
        if rows:
            db.execute('INSERT INTO events SELECT ' + ', '.join(['unnest(?)'] * len(rows[0])),
                       [list(column) for column in zip(*rows)])
        result = db.execute(f'''
            WITH transitions AS (
                SELECT *, lag(phase) OVER (PARTITION BY task_id ORDER BY seq) AS prior,
                    sum((phase='running' AND pos=0)::INT) OVER (PARTITION BY task_id ORDER BY seq) AS run_id
                FROM events
            ), runs AS (
                SELECT first(agent ORDER BY seq) AS agent, first(revision ORDER BY seq) AS revision,
                    first(lesson ORDER BY seq) AS lesson, first(task_class ORDER BY seq) AS task_class,
                    arg_max(phase, seq) AS final_phase,
                    count(*) FILTER (prior='blocked' AND phase IN ('verified','awaiting_approval')) AS recoveries,
                    -- A failed Verify writes evidence; ArtifactUnavailable clears it.
                    count(*) FILTER (prior='blocked' AND phase='blocked' AND has_evidence) AS still_blocked
                FROM transitions GROUP BY task_id, run_id
            ), filtered_runs AS (
                SELECT * FROM runs {where_clause}
            )
            SELECT count(*) AS samples,
                count(*) FILTER (final_phase='complete') AS verified_passes,
                count(*) FILTER (final_phase='failed') AS failures,
                count(*) FILTER (final_phase='cancelled') AS cancelled,
                count(*) FILTER (final_phase='interrupted') AS interrupted,
                samples - verified_passes - failures - cancelled - interrupted AS unknown,
                coalesce(sum(recoveries + still_blocked), 0) AS verification_retries,
                coalesce(sum(recoveries), 0) AS verification_recoveries,
                verified_passes / nullif(verified_passes + failures, 0) AS pass_rate,
                CASE WHEN verified_passes + failures = 0
                     THEN 'not enough evidence' ELSE 'computed' END AS pass_rate_status,
                agent, revision, lesson, task_class, grouping(agent, task_class) AS grouping_id
            FROM filtered_runs GROUP BY GROUPING SETS ((), (agent, revision, lesson), (task_class))
            ORDER BY grouping_id DESC, agent, revision, lesson, task_class
        ''', params)
        fields = [field[0] for field in result.description]
        groups, classes = [], []
        for row in result.fetchall():
            metrics = dict(zip(fields, row))
            raw = metrics.pop('lesson')
            # GROUPING bits distinguish real null buckets from omitted dimensions.
            grouping = metrics.pop('grouping_id')
            if grouping == 3:
                del metrics['agent'], metrics['revision'], metrics['task_class']
                summary = {'evidence_kind': 'observational'} | metrics | counts
            elif grouping == 2:
                del metrics['agent'], metrics['revision']
                classes.append(metrics)
            else:
                del metrics['task_class']
                metrics['skills'] = pins.get(metrics['revision'])
                if raw:
                    lesson = json.loads(raw)
                    metrics['lesson'] = lesson
                    metrics['skills'] = [dict(p, digest=lesson['digest']) if p['name'] == lesson['skill'] else p
                                         for p in metrics['skills']]
                groups.append(metrics)
        if any(group['task_class'] is not None for group in classes):
            summary['by_task_class'] = classes
        if any(group['revision'] is not None for group in groups):
            summary['by_attribution'] = groups
        return summary


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('database', type=Path)
    parser.add_argument('owner')
    parser.add_argument('bot')
    parser.add_argument('project')
    parser.add_argument('task', nargs='?')
    parser.add_argument('--all-tasks', action='store_true',
                        help='aggregate across all tasks for owner, bot and project')
    parser.add_argument('--task-class', dest='task_class',
                        help='filter runs by starting task class')
    parser.add_argument('--agent', help='filter runs by starting agent')
    parser.add_argument('--revision', type=int,
                        help='filter runs by starting bot revision')
    args = parser.parse_args(argv)
    if args.all_tasks and args.task is not None:
        parser.error('TASK cannot be specified with --all-tasks')
    if not args.all_tasks and args.task is None:
        parser.error('TASK is required unless --all-tasks is specified')
    if args.revision is not None and args.revision < 1:
        parser.error('--revision must be a positive integer')
    return args


def main(argv=None):
    args = parse_args(argv)
    scope = (args.owner, args.bot, args.project) if args.all_tasks else (args.owner, args.bot, args.project, args.task)
    print(json.dumps(report(args.database, scope, task_class=args.task_class,
                            agent=args.agent, revision=args.revision), allow_nan=False))


if __name__ == '__main__':
    main()
