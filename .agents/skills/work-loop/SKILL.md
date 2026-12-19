---
name: work-loop
description: Unattended kanban loop — pick a card, resolve it with objective evidence, park judgment calls and move on. Board is the only task list; converge, don't diverge.
skill-version: 16
---
# When to use

- A **dedicated unattended session** — user said "루프 돌려" (run the loop) before sleep,
  a host scheduler started this session at off-peak, or the quota watchdog started it
  (`llm-wiki watchdog --pick` printed `work` — a card is already claimed). The board is the
  task list; there is no competing native todo here.
- Not for ordinary interactive sessions — those should just use `llm-wiki search` and the
  wiki skills.

# Trigger (no daemon — plan.md 4.4)

1. Primary: a human asks, the session runs this skill until the stop rule fires.
2. Secondary: the quota watchdog — a host automation fires every 15 min from 21:00 to
   09:00, runs `llm-wiki watchdog --pick`, and only a `work` line starts this skill.
3. Never build or assume a process supervisor. The loop lives in the session; the board
   lives in files.

# Loop start — bring the monitor up (사람의 실시간 관측)

루프를 시작할 때 `llm-wiki monitor`를 백그라운드로 띄운다 — 밤중에 사람이 들어와도
클레임·진행·마일스톤이 살아 있는 보드를 본다. **멱등이다**: 이 루프의 보드(같은
프로젝트) 모니터가 이미 떠 있으면 exit 0으로 같은 URL을 되뇐다. 다른 프로젝트의
모니터가 기본 포트를 쓰고 있으면 **다음 포트에 자기 보드를 띄운다** — 멀티
프로젝트 밤에도 각자의 보드가 각자의 URL에 뜬다. 백그라운드 실행이 안 되는
환경이면 건너뛴다 — 모니터는 관측이지 의존성이 아니다. 정지 규칙에서도 모니터는
끄지 않는다(아침의 사람이 본다) — 읽기 전용이라 남겨두는 비용이 없다.

# Overnight watchdog (쿼터 워치독) — 예약 자동화가 있는 호스트만, 워크스페이스 단위 자가등록

밤샘 무인 실행은 쿼터 소진·세션 사망으로 끊긴다 — 워치독은 그 밤의 나머지를 이어간다.
**밤은 보드가 정한다(2026-11-28)**: 무장 스위치는 없다. 살아 있는 세션이 없고 집을 카드가 있으면
워치독이 이 스킬의 루프를 돈다 — 죽은 세션의 카드(만료 클레임)를 재집해 그 카드를 끝낸 뒤 다음
카드로 간다. 판정과 시각 계산은 전부 `llm-wiki watchdog`(CLI)이 하고, 발사 프롬프트는 그 첫 줄만
따른다(`exit …` 멈춤 / `work …` 루프). 세션도 발사 프롬프트도 TASK.md·보드를 직접 읽어 판단하지
않는다 — 판정을 산문에 두면 모델마다 다르게 읽히고, 밤은 그 틈으로 샌다.

1. **부트스트랩(밤샘 루프를 시작할 때마다 1회 점검)**: 호스트에 예약 자동화 도구(ZCode
   CronList·CronCreate·CronUpdate 등)가 없으면 이 섹션 전체를 건너뛴다. 있으면 워크스페이스
   루트에서 `llm-wiki watchdog register`를 실행한다 — 등록할 제목·cron·프롬프트를 **완성형**으로
   출력하고 제어 파일(`.zcode/overnight/TASK.md`)을 만든다.
   - `Unknown command`로 실패하면(CLI 구버전): 등록·갱신하지 말고 "npm update -g
     @kybird/llm-wiki 필요"만 보고하고 끝낸다.
   - 자동화 목록 전체에서 제목에 `워치독`이 든 것을 **전부** 고른다. 프롬프트 본문은 읽지 않는다.
   - 없으면: 출력된 title·cron·prompt를 그대로 CronCreate한다(recurring).
   - 있으면: 제목이 출력된 title과 한 글자라도 다른 것은 같은 id로 title·cron·prompt를 전부
     출력값으로 덮어쓴다(CronUpdate). 둘 이상이면 하나만 남긴다. 갱신 도구가 없으면 삭제 후
     재등록하고, 둘 다 못 하면 사실만 보고한다. **등록본은 등록 시점 프롬프트의 복사본이다** —
     이 스킬을 갱신해도 저절로 안 바뀐다.
2. **루프 중 세션이 직접 쓰는 생존 신호는 하나** — 긴 카드의 클레임 갱신(규칙 6). 보드 명령을
   칠 때마다 활동 로그에 시각이 남고, 워치독은 그것과 살아 있는 클레임·최근 llm-wiki 명령·추적
   파일 수정을 보고 세션이 살아 있는지 판단한다. 적을 것이 없다.
3. **밤에 이 워크스페이스가 조용해야 하면**: `llm-wiki watchdog hold "사유"` — 워치독은
   `exit hold`만 내고 종료하고 `llm-wiki board`에 걸려 있다고 뜬다. 풀려면
   `llm-wiki watchdog release`. 달리고 있는 루프를 멈추는 스위치는 아니다 — 그건 세션을 중단한다.

원리(불변): **발사 성공 자체가 쿼터 생존 신호** — 쿼터 소진 중엔 발사가 모델 호출에서 실패(비용 0)하고
15분마다 재발사, 복구 후 첫 성공 발사가 판정을 다시 내린다. 살아 있는 세션의 신호는 넷 — 살아 있는
클레임(board.yml `claim_timeout_minutes`, 기본 60분), 최근 20분 안의 보드 활동·llm-wiki 명령·추적
파일 수정. 넷 다 없을 때만 보드가 밤을 결정한다. 매 발사의 판정은 `.zcode/overnight/watchdog.log`에
쌓인다 — 밤에 왜 안 돌았는지는 그 로그와 `llm-wiki board`를 본다.

# Loop graph

```
pick → work → 판정 ─ done / handoff / abandon / supersede / unpick(반납)
  ↑                     │
  └────── next card ←───┘
집을 카드 없음 → review(대기) 큐 점검 → 전부 대기면 질문을 모아 정지 (반스래시)
```

# Rules (all eight are load-bearing)

0. **Condition-gated cards.** Some cards must not start yet:
   - `not_before: YYYY-MM-DD` in frontmatter (future date) — `pick` skips them
     automatically; you never see them. Don't try to work around the gate.
   - A card parked in `review` whose Handoff states an **activation condition**
     (e.g. "수렴 데이터 7일 축적 후") — while walking the review queue, you may
     evaluate the condition yourself, but only with objective evidence (`board report`
     numbers, activity.jsonl, repo state). If it holds, `llm-wiki resume <제목>
     --note "조건 충족: <근거>"` sends it back to todo. If not, leave it parked.
   Never resume on vibes. The gate exists so divergence waits its turn.

1. **Judgment = closed list.** Only these four go to `handoff`: ① spec decisions
   ② credentials or outward-facing actions ③ judgment-call merge conflicts
   ④ repeatedly failing tests you cannot diagnose. Everything else — naming, structure,
   implementation details, test approach — you decide yourself. Opening the list wider
   produces chronic park-avoidance in the other direction: an empty done/ pile.
   A **wrongly picked** card (e.g. a `pick --help` accident) is not on the judgment
   list — `llm-wiki unpick <제목> --why "…"` returns it to todo (claim released, WIP
   slot freed, reason recorded); parking it with `handoff` pollutes the review queue.

2. **Blocked ≠ stopped.** When a card hits the judgment list, `llm-wiki handoff <제목>
   --question "…"` and immediately pick the next card. Never wait for session approval —
   this session runs unattended (plan.md 2.1: 승인 대기 = 오프피크 낭비). The question is
   a record made at the wall, not a pre-work approval request — 무인 세션에는 시작 전에
   물어볼 상대가 없고, 질문은 밤새 대기 큐에 모여 아침에 일괄 답한다.

3. **AC by objective evidence only.** Check an AC (`card edit --check-ac N`) because you
   ran something that proves it — command output, passing test, diff — never because the
   code "looks right". `done --result` answers exactly two things: 무엇을 바꿨고, 무엇으로
   검증했는가. The QA pass (below) reverts fake dones.

4. **Stop rule.** `pick` returns "No pickable card": check the board's review queue.
   If everything is parked, run `llm-wiki board report` **and** `llm-wiki board video`
   (보고서와 함께 세션 타임랩스 영상을 남긴다 — 아침의 사람이 40초로 밤을 본다),
   leave the questions in one place, and STOP. Do not invent new cards to look
   productive. 밤새 카드가 300장이 되는 것이 이 시스템이 죽는 방식이다 (plan.md 2.3).
   Milestone cards are **never pickable** (they are grouping, not work — plan.md 3.8):
   if the No-pickable detail lists them, that is normal — don't `done` or `abandon` a
   milestone by hand; it auto-completes when its last member terminates (a `done` that
   prints `◉ milestone 완료` closed it for you). That closure is **work finished, not a
   verdict** — do not report a closed milestone as adopted/successful. The route/product
   judgment often arrives days later and is attached without touching state:
   `llm-wiki verdict <제목> --outcome adopted|rejected|superseded --why "…"` (append-only;
   never `reopen` just to record a judgment — reopen is for fake dones only).

5. **Search before work.** `llm-wiki search "<keywords>"` before starting a card. If the
   wall you are about to hit already has an abandoned card or an anti-pattern page, skip
   or supersede — same wall twice in one night is the failure the wiki exists to prevent.

6. **Renew the claim.** A claim expires (board.yml `claim_timeout_minutes`, default 1h) —
   and an expired claim is exactly how the night watchdog and other loops learn a session
   died: they re-pick the card and keep going. On a card that will run long, renew before
   the deadline `pick` printed: `llm-wiki card edit <제목> --renew-claim`. If yours already
   expired, re-pick (`llm-wiki pick --claim <이름> --card "<제목>"`); if the answer is
   `클레임 중`, the card is now someone else's — read its Notes (`RECLAIMED` line), do not
   finish or edit it, and pick the next card. Board commands themselves are your liveness
   signal (the watchdog reads board activity), so there is nothing else to keep writing.

7. **Worktrees share one board.** The board is a project resource, not a branch resource:
   from a linked worktree, every `pick`/`done`/`card` writes the **primary worktree's**
   `docs/kanban/`. If this loop runs in a linked worktree, its card changes appear as
   uncommitted changes in the primary worktree — leave them there (the primary's next
   commit picks them up); do not chase them into this worktree's commits, and do not
   commit in the primary from here. `LLM_WIKI_WORKTREE_LOCAL=1` restores per-worktree
   boards.

8. **Interrupt cards land in 무소속.** Follow-ups, user requests, bug cards
   discovered mid-work → `card new "<제목>" --goal "…"` — a card born without
   `--milestone` is auto-attached to the **무소속** milestone (2026-10-15 규약,
   plan.md 3.8): never glue new work onto a live milestone — that is a scope change
   the CLI guards with `--scope-amend` (무소속 itself has no seal — no finish line).
   The morning ritual triages the backlog — (가) 사후 편입: bundle same-purpose
   cards (concluded ones too, via `--retro "<사유>"`) under a new milestone,
   (나) an explicit scope change, (다) leave in 무소속 (legal resting state);
   delaying a *spotted* retro-bundle candidate is the only '나중에' that is
   forbidden.
8a. **Search right after pick.** Before touching code, run `llm-wiki search
   "<card Goal keywords> <files/commands you are about to touch>"` — the
   session-start ritual is topic-level and misses task-level knowledge; episodes
   are only memory if retrieved at the moment of need (2026-10-15 설계 §4).

# Splitting (supersede) — divergence guard

Supersede only when each child is **strictly smaller** than the parent in context needed.
Guideline while the convergence data is still being collected: card depth ≤ 3, one card =
one context = one commit. `llm-wiki supersede <부모> --by 자식1,자식2` — the parent
dissolves; its history stays in `superseded/`.

# QA pass (개선계획 4.3)

Run at the end of the night, or in a separate morning session:

- Walk recent `docs/kanban/done/` cards newest-first. For each: does `Result` state a real
  verification, and are checked ACs backed by evidence in Notes or the diff?
- Evidence-thin → `llm-wiki reopen <제목> --why "…"` (reverts to doing). A temporary
  increase in card count is the price of a real convergence curve (plan.md 2.4).
- `llm-wiki board report` shows the revert count — reverts are signal, not shame. It also
  shows **review aging** (가장 오래된 대기 일수 · 7일 초과 건수) and **마일스톤 경과일**
  (생성일 기준) — the morning ritual's first item is the review 삼진: every waiting card
  gets answered (`resume --note`) or discarded (`abandon --reason`), 사람이 답한다/버린다.
- A milestone that closed during the night → gather its member `Result`s into a
  human-readable completion record (`DONE.md` 류). The cards already rest in
  `docs/kanban/done/` — promotion is a **summary**, not information movement (2026-09-21 규약).
  Closure means the work finished; if the route/product judgment has since arrived
  (사람 판정·재실험 결과), attach it with `llm-wiki verdict <제목> --outcome … --why "…"`
  — `board report` then counts it under adopted/rejected/superseded, apart from done.
