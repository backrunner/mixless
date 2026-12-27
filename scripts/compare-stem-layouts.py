#!/usr/bin/env python3
"""Plan and score matched four- and six-stem recordings on a fixed queue."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys

from automix_eval.layouts import paired, validate

SCRIPTS = Path(__file__).resolve().parent


def read(path):
    return json.loads(path.read_bytes())


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('four', 'six', 'output'):
        parser.add_argument('--' + name, type=Path, required=True)
    parser.add_argument('--bin-dir', type=Path, default=Path('target/release/examples'))
    parser.add_argument('--best', action='store_true', help='Freeze the four-stem Best order for both layouts')
    parser.add_argument('--drop-cut', action='store_true',
                        help='Probe Drop Cut eligibility on both layouts. Keep and count fallbacks separately.')
    for name in ('paths', 'models', 'cache'):
        parser.add_argument('--' + name, type=Path, help='Supply together for native PCM comparison')
    args = parser.parse_args()
    render = (args.paths, args.models, args.cache)
    if any(render) and not all(render):
        parser.error('Supply --paths, --models and --cache together')
    tracks = {'four': read(args.four), 'six': read(args.six)}
    validate(tracks['four'], tracks['six'])
    paths = read(args.paths) if args.paths else None
    if paths is not None and len(paths) != len(tracks['four']):
        parser.error('Expected one source path per recording')
    root = args.output
    root.mkdir(parents=True, exist_ok=False)
    binary = args.bin_dir / 'automix-audit'
    env = {k: v for k, v in os.environ.items() if not k.startswith('AUDIT_')}

    def run(*command, **settings):
        subprocess.run(command, check=True, env=dict(env, **settings))

    if args.best:
        run(binary, args.four, '--stems', '--summary', '--best', AUDIT_ORDER_OUT=root / 'order.json')
        order = read(root / 'order.json')
        if sorted(order) != list(range(len(tracks['four']))):
            raise ValueError('Invalid Best permutation')
        tracks = {name: [values[i] for i in order] for name, values in tracks.items()}
        if paths is not None:
            paths = [paths[i] for i in order]
    if paths is not None:
        (root / 'paths.json').write_text(json.dumps(paths))
    files = {}
    for name, values in tracks.items():
        files[name] = root / (name + '.json')
        files[name].write_text(json.dumps(values, separators=(',', ':'), allow_nan=False))

    reference = files['six']
    result = {'order': 'frozen_four_best' if args.best else 'fixed',
              'planner_sha256': digest(binary), 'reference_sha256': digest(reference),
              'reference': 'v3', 'layouts': {}}
    if args.drop_cut:
        result['requested_strategy'] = 'drop_cut'
    rows = {}
    for name, analyses in files.items():
        out = root / name
        out.mkdir()
        plans, observer = out / 'plans.json', out / 'observer.json'
        run(binary, analyses, '--stems', '--summary', *(['--drop-cut'] if args.drop_cut else []),
            AUDIT_PLANS_OUT=plans)
        run(sys.executable, SCRIPTS / 'evaluate-automix.py', '--analyses', reference,
            '--plans', plans, '--output', observer)
        report = read(observer)
        run_data = report['runs'][0]
        chain = read(plans)
        expected = [t['track_id'] for t in tracks[name]]
        if [p['summary']['pair'] for p in chain] != [expected[i:i + 2] for i in range(len(expected) - 1)]:
            raise ValueError('Planner did not produce the full queue')
        if any(p.get('stem_mix' if name == 'six' else 'six_stem_mix') for p in chain):
            raise ValueError('Planner used the wrong mixer')
        if any(p.get('requires_stems') and not (p.get('stem_mix') or p.get('six_stem_mix')) for p in chain):
            raise ValueError('Missing required mixer envelopes')
        result['observer_version'] = report['observer_version']
        result['realism_version'] = run_data['realism']['version']
        details = result['layouts'][name] = {
            'analyses_sha256': digest(analyses), 'plans_sha256': digest(plans),
            'separators': sorted({t['stems']['separator_sha256'] for t in tracks[name]}),
            'routed_pairs': sum(bool(p.get('stem_mix') or p.get('six_stem_mix')) for p in chain),
            'independent_pairs': sum(any(deck[2] != deck[4] or deck[2] != deck[5]
                                         for deck in p['six_stem_mix'].values())
                                     for p in chain if p.get('six_stem_mix')),
            'fallbacks': run_data['summary']['fallbacks'],
            'unsupported': run_data['summary']['unsupported_pairs'],
            'violations': run_data['summary']['violation_pairs'],
        }
        rows[name] = [{'pair': p['pair'], 'strategy': p['strategy'], 'realism': p['realism']['score']}
                      for p in run_data['pairs']]
        if [r['pair'] for r in rows[name]] != [p['summary']['pair'] for p in chain]:
            raise ValueError('Observer pair order differs from plan')
        if args.drop_cut or any(p['strategy'] == 'drop_cut' for p in run_data['pairs']):
            details['drop_cuts'] = [{'pair': p['pair'], 'dry': p['drop_landing']}
                                    for p in run_data['pairs'] if p['strategy'] == 'drop_cut']
        if paths is not None:
            wav, pcm, scores = out / 'set.wav', out / 'pcm.json', out / 'score.json'
            run(args.bin_dir / 'render-set', analyses, root / 'paths.json', plans, args.models, args.cache, wav)
            run(args.bin_dir / 'perceptual-bench', wav, out / 'set.audit.json', out / 'set.routing.jsonl',
                analyses, plans, pcm, '--sources', root / 'paths.json')
            run(sys.executable, SCRIPTS / 'benchmark-natural-mix.py', 'score', '--eval', observer,
                '--plans', plans, '--analyses', analyses, '--pcm', pcm, '--output', scores,
                *(['--reference', reference] if name == 'four' else []))
            score = read(scores)
            quality = score['quality']
            if not quality['source_hashes_checked']:
                raise ValueError('Unverified originals')
            details['recordings'] = quality['source_blake3']
            for cut, measured in zip(details.get('drop_cuts', []),
                                     (q for q in quality['transitions'] if 'drop_landing' in q), strict=True):
                if cut['pair'] != measured['pair']:
                    raise ValueError('Drop Cut order differs from the master audit')
                cut['master'] = measured['drop_landing']
            for row, q in zip(rows[name], quality['transitions'], strict=True):
                row['content_status'] = q['content']['status']
                row['content_unknown'] = q['content'].get('unknown', [])
                for axis in ('spectral_naturalness', 'level_continuity', 'output_naturalness',
                             'progression_match', 'content_fit', 'quality_before_content',
                             'transition_quality'):
                    row[axis] = q[axis]
                row['complete_quality'] = q['transition_quality'] if row['content_status'] == 'observed' else None
    if paths is not None:
        if result['layouts']['four']['recordings'] != result['layouts']['six']['recordings']:
            raise ValueError('Source files changed during comparison')
        result['score_version'] = score['version']
    result['pairs'] = rows
    result['scores'] = {k: paired(rows['four'], rows['six'], k)
                        for k in rows['four'][0] if k not in ('pair', 'strategy', 'content_status', 'content_unknown')}
    (root / 'comparison.json').write_text(json.dumps(result, indent=2, allow_nan=False) + '\n')
    print(json.dumps(result['scores'], indent=2))


if __name__ == '__main__':
    main()
