#!/usr/bin/env python3
"""Score natural listening quality & compare baseline vs candidate against non-regression gates."""
import argparse
import json
from pathlib import Path

from automix_eval.perceptual import compare_reports, evaluate_set_naturalness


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

    s_cmp = sub.add_parser('compare', help='Compare baseline and candidate naturalness reports')
    s_cmp.add_argument('--baseline', type=Path, required=True)
    s_cmp.add_argument('--candidate', type=Path, required=True)
    s_cmp.add_argument('--baseline-sec', type=float)
    s_cmp.add_argument('--candidate-sec', type=float)
    s_cmp.add_argument('--output', type=Path)

    args = parser.parse_args()
    if args.cmd == 'score':
        report = evaluate_set_naturalness(
            load(args.eval),
            load(args.plans),
            load(args.analyses),
            pcm_report=load(args.pcm) if args.pcm else None,
            metadata=load(args.meta) if args.meta else None,
        )
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(report, indent=2) + '\n')
        print(json.dumps(report['axes'], indent=2))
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
