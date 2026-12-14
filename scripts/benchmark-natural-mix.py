#!/usr/bin/env python3
"""Score natural listening quality & compare baseline vs candidate against non-regression gates."""
import argparse
import hashlib
import json
from pathlib import Path

from automix_eval.perceptual import compare_reports, evaluate_set_naturalness
from automix_eval.quality import corpus


def load(path):
    return json.loads(Path(path).read_text())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='cmd', required=True)

    s_eval = sub.add_parser('score', help='Score one set from eval, plans, analyses and optional PCM bench JSON')
    s_eval.add_argument('--eval', type=Path, required=True)
    s_eval.add_argument('--plans', type=Path, required=True)
    s_eval.add_argument('--analyses', type=Path, required=True)
    s_eval.add_argument('--pcm', type=Path)
    s_eval.add_argument('--meta', type=Path)
    s_eval.add_argument('--output', type=Path, required=True)

    s_pool = sub.add_parser('summarize', help='Pool one PCM score report per set')
    s_pool.add_argument('reports', type=Path, nargs='+')
    s_pool.add_argument('--output', type=Path, required=True)

    s_cmp = sub.add_parser('compare', help='Compare baseline and candidate naturalness reports')
    s_cmp.add_argument('--baseline', type=Path, required=True)
    s_cmp.add_argument('--candidate', type=Path, required=True)
    s_cmp.add_argument('--baseline-sec', type=float)
    s_cmp.add_argument('--candidate-sec', type=float)
    s_cmp.add_argument('--output', type=Path)

    args = parser.parse_args()
    if args.cmd == 'score':
        observer = load(args.eval)
        pcm = load(args.pcm) if args.pcm else None
        if pcm and pcm.get('version') in (3, 4):
            for name, path in [('plans', args.plans), ('analyses', args.analyses)]:
                digest = hashlib.sha256(path.read_bytes()).hexdigest()
                if digest != pcm.get(name + '_sha256') or digest not in observer.get('input_sha256', {}).values():
                    parser.error(f'{name} differ from the PCM or observer inputs')
        report = evaluate_set_naturalness(
            observer,
            load(args.plans),
            load(args.analyses),
            pcm_report=pcm,
            metadata=load(args.meta) if args.meta else None,
        )
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(report, indent=2, allow_nan=False) + '\n')
        result = dict(report['axes'])
        if report['quality']:
            summary = report['quality']['summary']
            result['coverage'] = summary['transition_quality']
            if 'content_fit' in summary:
                result['content_coverage'] = summary['content_fit']
                result['partial_content'] = summary['partial_content']
            if 'seam' in summary:
                result['seam'] = summary['seam']
        print(json.dumps(result, indent=2))
    elif args.cmd == 'summarize':
        report = corpus((p.stem, load(p)) for p in args.reports)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(report, indent=2, allow_nan=False) + '\n')
        print(json.dumps(report['summary'], indent=2))
    else:
        res = compare_reports(
            load(args.baseline),
            load(args.candidate),
            baseline_sec=args.baseline_sec,
            candidate_sec=args.candidate_sec,
        )
        if args.output:
            args.output.parent.mkdir(parents=True, exist_ok=True)
            args.output.write_text(json.dumps(res, indent=2) + '\n')
        print(json.dumps(res, indent=2))


if __name__ == '__main__':
    main()
