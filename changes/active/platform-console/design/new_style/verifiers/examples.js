// Offline Verifier design fixtures. See review.md for provenance.
window.verifierExamples=[
  {
    "yaml": "apiVersion: wyrd/v1\nkind: Verifier\nmetadata: {name: refund-review, version: 1.0.0}\nspec:\n  description: Check the policy document, the refund amount and the approval recorded in the answer.\n  inputs:\n    answer: {type: json}\n    policy: {type: media, formats: [pdf]}  # a file, uploaded by your code\n  steps:  # run before the requirements; later steps read earlier outputs\n    - id: policy-text\n      action: {kind: extract, from: inputs.policy}  # PDF to text, page by page\n      requirements:\n        - id: policy-format\n          statement: The policy is a PDF document.\n          check: {kind: assert, path: steps.policy-text.output.format, operator: equals, expected: pdf}\n    - id: compare\n      action:\n        kind: code\n        entrypoint: compare\n        # steps.<id>.output reads a step's result; this step waits for policy-text\n        inputs: {pages: steps.policy-text.output.pages, answer: inputs.answer}\n        source:\n          inline: |\n            def compare(pages, answer):\n                text = \" \".join(page[\"text\"] for page in pages)\n                # \"Refunds of up to 100 dollars are approved ...\"\n                limit = int(text.split(\"up to \")[1].split(\" \")[0])\n                return {\"within_limit\": answer[\"refund\"] <= limit}\n  requirements:\n    - id: within-limit\n      statement: The refund offered is within the policy limit\n      check: {kind: assert, path: steps.compare.output.within_limit, operator: equals, expected: true}  # reads the step's output\n    - id: approval-recorded\n      statement: The refund has a recorded approval.\n      check: {kind: assert, path: inputs.answer.approved, operator: equals, expected: true}\n  decide: all",
    "card": {
      "apiVersion": "wyrd/v1",
      "kind": "Verifier",
      "metadata": {
        "name": "refund-review",
        "version": "1.0.0"
      },
      "spec": {
        "description": "Check the policy document, the refund amount and the approval recorded in the answer.",
        "inputs": {
          "answer": {
            "type": "json"
          },
          "policy": {
            "type": "media",
            "formats": [
              "pdf"
            ]
          }
        },
        "steps": [
          {
            "id": "policy-text",
            "action": {
              "kind": "extract",
              "from": "inputs.policy"
            },
            "requirements": [
              {
                "id": "policy-format",
                "statement": "The policy is a PDF document.",
                "check": {
                  "kind": "assert",
                  "path": "steps.policy-text.output.format",
                  "operator": "equals",
                  "expected": "pdf"
                }
              }
            ]
          },
          {
            "id": "compare",
            "action": {
              "kind": "code",
              "entrypoint": "compare",
              "inputs": {
                "pages": "steps.policy-text.output.pages",
                "answer": "inputs.answer"
              },
              "source": {
                "inline": "def compare(pages, answer):\n    text = \" \".join(page[\"text\"] for page in pages)\n    # \"Refunds of up to 100 dollars are approved ...\"\n    limit = int(text.split(\"up to \")[1].split(\" \")[0])\n    return {\"within_limit\": answer[\"refund\"] <= limit}\n"
              }
            }
          }
        ],
        "requirements": [
          {
            "id": "within-limit",
            "statement": "The refund offered is within the policy limit",
            "check": {
              "kind": "assert",
              "path": "steps.compare.output.within_limit",
              "operator": "equals",
              "expected": true
            }
          },
          {
            "id": "approval-recorded",
            "statement": "The refund has a recorded approval.",
            "check": {
              "kind": "assert",
              "path": "inputs.answer.approved",
              "operator": "equals",
              "expected": true
            }
          }
        ],
        "decide": "all"
      }
    }
  },
  {
    "yaml": "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: code-review\n  version: 1.1.0\nspec:\n  description: Eight independent sweeps, an independent critic and three-sweep consensus review the pinned pull request before one final report is judged.\n  steps:\n    - id: pr\n      action: {kind: extract, extractor: pull_request}\n    - id: sweeps\n      depends_on: [pr]\n      foreach: {count: 8}\n      action:\n        kind: agent\n        agent: {kind: Agent, name: code-reviewer, version: 1.1.0}\n        inputs: {sweep: item_index, pr: steps.pr.output.pr, changes: steps.pr.output.changes, context: steps.pr.output.context}\n        workspace: {/inputs/pr.json: steps.pr.output}\n    - id: critic\n      depends_on: [sweeps]\n      action:\n        kind: agent\n        agent: {kind: Agent, name: code-review-critic, version: 1.0.0}\n        inputs: {pr: steps.pr.output.pr, changes: steps.pr.output.changes, context: steps.pr.output.context, sweeps: steps.sweeps.output}\n        workspace: {/inputs/pr.json: steps.pr.output}\n    - id: consensus\n      depends_on: [critic]\n      action:\n        kind: code\n        entrypoint: consolidate\n        inputs: {sweeps: steps.sweeps.output, critique: steps.critic.output}\n        source:\n          inline: |\n            def consolidate(sweeps, critique):\n                if len(sweeps) != 8:\n                    raise ValueError(\"The review requires eight settled sweeps.\")\n                limitations = []\n                for analysis in sweeps + [critique]:\n                    for limitation in analysis[\"coverage\"][\"limitations\"]:\n                        if limitation not in limitations:\n                            limitations.append(limitation)\n                complete = all(analysis[\"coverage\"][\"complete\"] for analysis in sweeps + [critique])\n                referenced = set()\n                findings = []\n                decisions = []\n                ids = set()\n                for group in critique[\"groups\"]:\n                    support = set()\n                    for reference in group[\"support\"]:\n                        sweep, index = reference[\"sweep\"], reference[\"index\"]\n                        if not 0 <= sweep < len(sweeps) or not 0 <= index < len(sweeps[sweep][\"findings\"]):\n                            raise ValueError(\"The critic referenced an unknown candidate.\")\n                        if (sweep, index) in referenced:\n                            raise ValueError(\"The critic assigned a candidate to more than one group.\")\n                        referenced.add((sweep, index))\n                        support.add(sweep)\n                    primary = group[\"primary\"]\n                    key = (primary[\"sweep\"], primary[\"index\"])\n                    if not any(reference == primary for reference in group[\"support\"]):\n                        raise ValueError(\"The representative must belong to its support group.\")\n                    accepted = group[\"accepted\"] and len(support) >= 3\n                    decisions.append({\"primary\": primary, \"supporting_sweeps\": sorted(support), \"accepted\": accepted, \"reason\": group[\"reason\"] if not group[\"accepted\"] or accepted else \"Fewer than three independent sweeps support this finding.\"})\n                    if accepted:\n                        finding = dict(sweeps[key[0]][\"findings\"][key[1]])\n                        if finding[\"id\"] in ids:\n                            finding[\"id\"] = f'{finding[\"id\"]}-s{key[0]}i{key[1]}'\n                        ids.add(finding[\"id\"])\n                        findings.append(finding)\n                expected = {(sweep, index) for sweep, analysis in enumerate(sweeps) for index in range(len(analysis[\"findings\"]))}\n                if referenced != expected:\n                    raise ValueError(\"The critic must account for every sweep candidate.\")\n                return {\"summary\": critique[\"summary\"], \"coverage\": {\"complete\": complete, \"limitations\": limitations}, \"findings\": findings, \"decisions\": decisions}\n    - id: report\n      depends_on: [consensus]\n      action:\n        kind: code\n        entrypoint: render\n        inputs: {analysis: steps.consensus.output}\n        source:\n          inline: |\n            def render(analysis):\n                return {\"format\": \"code_review\", \"version\": 1, \"summary\": analysis[\"summary\"], \"coverage\": analysis[\"coverage\"], \"findings\": analysis[\"findings\"]}\n  requirements:\n    - id: acceptable-review\n      statement: The review is complete with no critical or high findings\n      check:\n        kind: code\n        entrypoint: judge\n        inputs: {report: steps.report.output, pr: steps.pr.output.pr}\n        source:\n          inline: |\n            CITATIONS = [\n                {\"slot\": \"pull_request\", \"locator\": {\"json_pointer\": \"/pr/head/sha\"}},\n                {\"slot\": \"pull_request\", \"locator\": {\"json_pointer\": \"/review/comparison_base\"}},\n            ]\n\n            def judge(report, pr):\n                if not report[\"coverage\"][\"complete\"]:\n                    return {\"outcome\": \"inconclusive\", \"reason\": \"The review did not cover the whole change.\", \"citations\": CITATIONS}\n                if any(f[\"severity\"] in (\"critical\", \"high\") for f in report[\"findings\"]):\n                    return {\"outcome\": \"failed\", \"reason\": \"The review found critical or high issues.\", \"citations\": CITATIONS}\n                return {\"outcome\": \"passed\", \"reason\": \"The review is complete with no critical or high issues.\", \"citations\": CITATIONS}",
    "card": {
      "apiVersion": "wyrd/v1",
      "kind": "Verifier",
      "metadata": {
        "name": "code-review",
        "version": "1.1.0"
      },
      "spec": {
        "description": "Eight independent sweeps, an independent critic and three-sweep consensus review the pinned pull request before one final report is judged.",
        "steps": [
          {
            "id": "pr",
            "action": {
              "kind": "extract",
              "extractor": "pull_request"
            }
          },
          {
            "id": "sweeps",
            "depends_on": [
              "pr"
            ],
            "foreach": {
              "count": 8
            },
            "action": {
              "kind": "agent",
              "agent": {
                "kind": "Agent",
                "name": "code-reviewer",
                "version": "1.1.0"
              },
              "inputs": {
                "sweep": "item_index",
                "pr": "steps.pr.output.pr",
                "changes": "steps.pr.output.changes",
                "context": "steps.pr.output.context"
              },
              "workspace": {
                "/inputs/pr.json": "steps.pr.output"
              }
            }
          },
          {
            "id": "critic",
            "depends_on": [
              "sweeps"
            ],
            "action": {
              "kind": "agent",
              "agent": {
                "kind": "Agent",
                "name": "code-review-critic",
                "version": "1.0.0"
              },
              "inputs": {
                "pr": "steps.pr.output.pr",
                "changes": "steps.pr.output.changes",
                "context": "steps.pr.output.context",
                "sweeps": "steps.sweeps.output"
              },
              "workspace": {
                "/inputs/pr.json": "steps.pr.output"
              }
            }
          },
          {
            "id": "consensus",
            "depends_on": [
              "critic"
            ],
            "action": {
              "kind": "code",
              "entrypoint": "consolidate",
              "inputs": {
                "sweeps": "steps.sweeps.output",
                "critique": "steps.critic.output"
              },
              "source": {
                "inline": "def consolidate(sweeps, critique):\n    if len(sweeps) != 8:\n        raise ValueError(\"The review requires eight settled sweeps.\")\n    limitations = []\n    for analysis in sweeps + [critique]:\n        for limitation in analysis[\"coverage\"][\"limitations\"]:\n            if limitation not in limitations:\n                limitations.append(limitation)\n    complete = all(analysis[\"coverage\"][\"complete\"] for analysis in sweeps + [critique])\n    referenced = set()\n    findings = []\n    decisions = []\n    ids = set()\n    for group in critique[\"groups\"]:\n        support = set()\n        for reference in group[\"support\"]:\n            sweep, index = reference[\"sweep\"], reference[\"index\"]\n            if not 0 <= sweep < len(sweeps) or not 0 <= index < len(sweeps[sweep][\"findings\"]):\n                raise ValueError(\"The critic referenced an unknown candidate.\")\n            if (sweep, index) in referenced:\n                raise ValueError(\"The critic assigned a candidate to more than one group.\")\n            referenced.add((sweep, index))\n            support.add(sweep)\n        primary = group[\"primary\"]\n        key = (primary[\"sweep\"], primary[\"index\"])\n        if not any(reference == primary for reference in group[\"support\"]):\n            raise ValueError(\"The representative must belong to its support group.\")\n        accepted = group[\"accepted\"] and len(support) >= 3\n        decisions.append({\"primary\": primary, \"supporting_sweeps\": sorted(support), \"accepted\": accepted, \"reason\": group[\"reason\"] if not group[\"accepted\"] or accepted else \"Fewer than three independent sweeps support this finding.\"})\n        if accepted:\n            finding = dict(sweeps[key[0]][\"findings\"][key[1]])\n            if finding[\"id\"] in ids:\n                finding[\"id\"] = f'{finding[\"id\"]}-s{key[0]}i{key[1]}'\n            ids.add(finding[\"id\"])\n            findings.append(finding)\n    expected = {(sweep, index) for sweep, analysis in enumerate(sweeps) for index in range(len(analysis[\"findings\"]))}\n    if referenced != expected:\n        raise ValueError(\"The critic must account for every sweep candidate.\")\n    return {\"summary\": critique[\"summary\"], \"coverage\": {\"complete\": complete, \"limitations\": limitations}, \"findings\": findings, \"decisions\": decisions}\n"
              }
            }
          },
          {
            "id": "report",
            "depends_on": [
              "consensus"
            ],
            "action": {
              "kind": "code",
              "entrypoint": "render",
              "inputs": {
                "analysis": "steps.consensus.output"
              },
              "source": {
                "inline": "def render(analysis):\n    return {\"format\": \"code_review\", \"version\": 1, \"summary\": analysis[\"summary\"], \"coverage\": analysis[\"coverage\"], \"findings\": analysis[\"findings\"]}\n"
              }
            }
          }
        ],
        "requirements": [
          {
            "id": "acceptable-review",
            "statement": "The review is complete with no critical or high findings",
            "check": {
              "kind": "code",
              "entrypoint": "judge",
              "inputs": {
                "report": "steps.report.output",
                "pr": "steps.pr.output.pr"
              },
              "source": {
                "inline": "CITATIONS = [\n    {\"slot\": \"pull_request\", \"locator\": {\"json_pointer\": \"/pr/head/sha\"}},\n    {\"slot\": \"pull_request\", \"locator\": {\"json_pointer\": \"/review/comparison_base\"}},\n]\n\ndef judge(report, pr):\n    if not report[\"coverage\"][\"complete\"]:\n        return {\"outcome\": \"inconclusive\", \"reason\": \"The review did not cover the whole change.\", \"citations\": CITATIONS}\n    if any(f[\"severity\"] in (\"critical\", \"high\") for f in report[\"findings\"]):\n        return {\"outcome\": \"failed\", \"reason\": \"The review found critical or high issues.\", \"citations\": CITATIONS}\n    return {\"outcome\": \"passed\", \"reason\": \"The review is complete with no critical or high issues.\", \"citations\": CITATIONS}\n"
              }
            }
          }
        ]
      }
    }
  },
  {
    "yaml": "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: follows-policy\n  version: 1.0.0\nspec:\n  description: A refund decision letter follows the refund policy.\n  inputs:\n    letter: {type: media, formats: [markdown], max_bytes: 1048576}\n  steps:\n    # Turn the uploaded file into text the judge can read and cite by line.\n    - id: read-letter\n      action: {kind: extract, from: inputs.letter}\n  requirements:\n    - id: follows-policy\n      statement: The letter's refund decision follows the refund policy\n      check:\n        kind: agent\n        agent: {kind: Agent, name: policy-judge, version: 1.0.0}\n        inputs:\n          claim: requirement.statement\n          letter: steps.read-letter.output",
    "card": {
      "apiVersion": "wyrd/v1",
      "kind": "Verifier",
      "metadata": {
        "name": "follows-policy",
        "version": "1.0.0"
      },
      "spec": {
        "description": "A refund decision letter follows the refund policy.",
        "inputs": {
          "letter": {
            "type": "media",
            "formats": [
              "markdown"
            ],
            "max_bytes": 1048576
          }
        },
        "steps": [
          {
            "id": "read-letter",
            "action": {
              "kind": "extract",
              "from": "inputs.letter"
            }
          }
        ],
        "requirements": [
          {
            "id": "follows-policy",
            "statement": "The letter's refund decision follows the refund policy",
            "check": {
              "kind": "agent",
              "agent": {
                "kind": "Agent",
                "name": "policy-judge",
                "version": "1.0.0"
              },
              "inputs": {
                "claim": "requirement.statement",
                "letter": "steps.read-letter.output"
              }
            }
          }
        ]
      }
    }
  },
  {
    "yaml": "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: latency-budget\n  version: 1.0.0\nspec:\n  description: Checkout requests average at most 100 ms in each window.\n  inputs:\n    # Each recorded sample is one request's latency, in milliseconds.\n    latency: {type: samples, features: [latency]}\n  requirements:\n    - id: latency-within-budget\n      statement: Mean checkout latency stays at or below 100 ms\n      check:\n        kind: drift\n        on: inputs.latency\n        method: Custom\n        signal: {kind: Metric, name: latency}\n        condition: {kind: Statistical}\n        profile: {kind: Custom, metric_name: latency, baseline_value: 0.0, alert_threshold: 100.0}",
    "card": {
      "apiVersion": "wyrd/v1",
      "kind": "Verifier",
      "metadata": {
        "name": "latency-budget",
        "version": "1.0.0"
      },
      "spec": {
        "description": "Checkout requests average at most 100 ms in each window.",
        "inputs": {
          "latency": {
            "type": "samples",
            "features": [
              "latency"
            ]
          }
        },
        "requirements": [
          {
            "id": "latency-within-budget",
            "statement": "Mean checkout latency stays at or below 100 ms",
            "check": {
              "kind": "drift",
              "on": "inputs.latency",
              "method": "Custom",
              "signal": {
                "kind": "Metric",
                "name": "latency"
              },
              "condition": {
                "kind": "Statistical"
              },
              "profile": {
                "kind": "Custom",
                "metric_name": "latency",
                "baseline_value": 0.0,
                "alert_threshold": 100.0
              }
            }
          }
        ]
      }
    }
  },
  {
    "yaml": "apiVersion: wyrd/v1\nkind: Verifier\nmetadata: {name: refund-review, version: 1.1.0}\nspec:\n  description: Check the policy document, the refund amount and the approval recorded in the answer.\n  inputs:\n    answer: {type: json}\n    policy: {type: media, formats: [pdf]}  # a file, uploaded by your code\n  steps:  # run before the requirements; later steps read earlier outputs\n    - id: policy-text\n      action: {kind: extract, from: inputs.policy}  # PDF to text, page by page\n      requirements:\n        - id: policy-format\n          statement: The policy is a PDF document.\n          check: {kind: assert, path: steps.policy-text.output.format, operator: equals, expected: pdf}\n    - id: compare\n      action:\n        kind: code\n        entrypoint: compare\n        # steps.<id>.output reads a step's result; this step waits for policy-text\n        inputs: {pages: steps.policy-text.output.pages, answer: inputs.answer}\n        source:\n          inline: |\n            def compare(pages, answer):\n                text = \" \".join(page[\"text\"] for page in pages)\n                # \"Refunds of up to 100 dollars are approved ...\"\n                limit = int(text.split(\"up to \")[1].split(\" \")[0])\n                return {\"within_limit\": answer[\"refund\"] <= limit}\n  requirements:\n    - id: within-limit\n      statement: The refund offered is within the policy limit\n      check: {kind: assert, path: steps.compare.output.within_limit, operator: equals, expected: true}  # reads the step's output\n    - id: approval-recorded\n      statement: The refund has a recorded approval.\n      check: {kind: assert, path: inputs.answer.approved, operator: equals, expected: true}\n  decide: {pass_rate: {threshold: 0.65}}",
    "card": {
      "apiVersion": "wyrd/v1",
      "kind": "Verifier",
      "metadata": {
        "name": "refund-review",
        "version": "1.1.0"
      },
      "spec": {
        "description": "Check the policy document, the refund amount and the approval recorded in the answer.",
        "inputs": {
          "answer": {
            "type": "json"
          },
          "policy": {
            "type": "media",
            "formats": [
              "pdf"
            ]
          }
        },
        "steps": [
          {
            "id": "policy-text",
            "action": {
              "kind": "extract",
              "from": "inputs.policy"
            },
            "requirements": [
              {
                "id": "policy-format",
                "statement": "The policy is a PDF document.",
                "check": {
                  "kind": "assert",
                  "path": "steps.policy-text.output.format",
                  "operator": "equals",
                  "expected": "pdf"
                }
              }
            ]
          },
          {
            "id": "compare",
            "action": {
              "kind": "code",
              "entrypoint": "compare",
              "inputs": {
                "pages": "steps.policy-text.output.pages",
                "answer": "inputs.answer"
              },
              "source": {
                "inline": "def compare(pages, answer):\n    text = \" \".join(page[\"text\"] for page in pages)\n    # \"Refunds of up to 100 dollars are approved ...\"\n    limit = int(text.split(\"up to \")[1].split(\" \")[0])\n    return {\"within_limit\": answer[\"refund\"] <= limit}\n"
              }
            }
          }
        ],
        "requirements": [
          {
            "id": "within-limit",
            "statement": "The refund offered is within the policy limit",
            "check": {
              "kind": "assert",
              "path": "steps.compare.output.within_limit",
              "operator": "equals",
              "expected": true
            }
          },
          {
            "id": "approval-recorded",
            "statement": "The refund has a recorded approval.",
            "check": {
              "kind": "assert",
              "path": "inputs.answer.approved",
              "operator": "equals",
              "expected": true
            }
          }
        ],
        "decide": {
          "pass_rate": {
            "threshold": 0.65
          }
        }
      }
    }
  }
]
