// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const { test } = require('node:test');

// Exercise the actual privileged step, including its API reads and comment writes.
const workflow = readFileSync(join(__dirname, '../workflows/commit-verification.yml'), 'utf8');
const script = workflow.split('          script: |\n')[1]
  .split('\n').map(line => line.replace(/^ {12}/, '')).join('\n');
const runStep = new (Object.getPrototypeOf(async function () {}).constructor)(
  'github', 'context', 'core', script,
);
const marker = '<!-- infra-controller-commit-verification -->';
const repo = { owner: 'dsx-ai-factory', repo: 'infra-controller' };
const context = { repo, serverUrl: 'https://github.com', payload: { pull_request: { number: 123 } } };
const generateSha = digit => digit.repeat(40);
const generateCommit = (digit, verified, reason) => ({
  sha: generateSha(digit), commit: { verification: { verified, reason } },
});
let nextCommentDatabaseId = 1n;
const generateBotComment = (id, body, isMinimized = false) => ({
  id, fullDatabaseId: String(nextCommentDatabaseId++), body, isMinimized,
  author: { login: 'github-actions', __typename: 'Bot' },
});

/**
 * Serve PR #123 from memory. Each endpoint the step uses is a method, so a test
 * can wrap it with `t.mock.method` to count calls or inject a failure.
 */
class FakeGitHub {
  pr = { state: 'open', user: { login: 'contributor' }, base: { sha: generateSha('f'), ref: 'main' } };
  comments = [];
  // Comment creations and hides, in the order GitHub received them.
  writes = [];
  // Each change runs once, after an inspection reads the commit list and before it rechecks the PR.
  duringInspection = [];

  constructor(commits = [generateCommit('a', false, 'unsigned')]) {
    this.setCommits(commits);
  }

  /** Replace the commit list, keeping the PR's commit count and head in step. */
  setCommits(commits) {
    this.commits = commits;
    this.pr.commits = commits.length;
    this.pr.head = { sha: commits.at(-1).sha };
  }

  async getPull() {
    return structuredClone(this.pr);
  }

  async listCommits() {
    const commits = structuredClone(this.commits);
    this.duringInspection.shift()?.();
    return commits;
  }

  async listComments(cursor) {
    const start = cursor ? Number(cursor) : 0;
    const end = start + 100;
    return {
      nodes: structuredClone(this.comments.slice(start, end)),
      pageInfo: { hasNextPage: end < this.comments.length, endCursor: String(end) },
    };
  }

  async createComment(body) {
    const id = `IC_${101 + this.comments.length}`;
    this.comments.push(generateBotComment(id, body));
    this.writes.push({ method: 'create', id });
    return id;
  }

  async hideComment(id) {
    const comment = this.comments.find(comment => comment.id === id);
    assert.ok(comment && !comment.isMinimized);
    comment.isMinimized = true;
    this.writes.push({ method: 'minimize', id });
    return { isMinimized: true };
  }

  /** Expose the endpoints in the Octokit shape the step calls, checking each request's target. */
  client() {
    const request = { ...repo, pull_number: 123 };
    const listCommits = Symbol('listCommits');
    return {
      rest: {
        pulls: {
          listCommits,
          get: async args => {
            assert.deepEqual(args, request);
            return { data: await this.getPull() };
          },
        },
        issues: {
          createComment: async ({ body, ...target }) => {
            assert.deepEqual(target, { ...repo, issue_number: 123 });
            return { data: { node_id: await this.createComment(body) } };
          },
        },
      },
      paginate: async (endpoint, args) => {
        assert.equal(endpoint, listCommits);
        assert.deepEqual(args, { ...request, per_page: 100 });
        return this.listCommits();
      },
      graphql: async (query, variables) => {
        if (query.includes('query ReminderComments')) {
          assert.ok(query.includes('comments(first: 100, after: $cursor)'));
          const comments = await this.listComments(variables.cursor);
          return { repository: { pullRequest: { comments } } };
        }
        assert.ok(query.includes('mutation HideObsoleteReminder'));
        assert.ok(query.includes('classifier: OUTDATED'));
        return { minimizeComment: { minimizedComment: await this.hideComment(variables.id) } };
      },
    };
  }
}

/** Run the step once, collecting what it reports through `core` into `output`. */
async function run(github, output = { logs: [], warnings: [], failures: [] }) {
  await runStep(github.client(), context, {
    info: message => output.logs.push(message),
    warning: message => output.warnings.push(message),
    setFailed: message => output.failures.push(message),
  });
  return output;
}

test('new comments follow changing results and older reminders become outdated', async () => {
  const github = new FakeGitHub([generateCommit('a', false, 'unsigned'), generateCommit('b', false, 'unknown_key')]);
  const { logs } = await run(github);
  const first = github.comments[0].body;
  assert.match(first, /@contributor/);
  assert.match(first, /`unsigned`: No signature/);
  assert.match(first, /`unknown_key`: Signing key not registered/);
  assert.ok(first.includes(`/commit/${generateSha('a')}`));
  assert.ok(first.includes(`/commit/${generateSha('b')}`));
  assert.ok(logs.some(message => message.includes(`inspecting head ${generateSha('b')}`)));
  assert.ok(logs.some(message => message.includes('inspected 2 of 2 commits; 2 unverified')));
  assert.ok(logs.some(message => message.includes('posted reminder IC_101')));

  github.commits[0].commit.verification = { verified: true, reason: 'valid' };
  await run(github);
  assert.doesNotMatch(github.comments[1].body, /`unsigned`/);
  assert.match(github.comments[1].body, /1 of the 2 inspected/);
  assert.equal(github.comments[0].body, first, 'old comment text must remain intact');
  assert.equal(github.comments[0].isMinimized, true);

  github.commits[1].commit.verification = { verified: true, reason: 'valid' };
  const resolved = await run(github);
  assert.match(github.comments[2].body, /All commits in this PR now have verified signatures/);
  assert.ok(resolved.logs.some(message => message.includes('hid obsolete reminder IC_102 as outdated')));
  assert.ok(resolved.logs.some(message => message.includes('1 obsolete comments hidden')));
  const rerun = await run(github);
  assert.equal(github.writes.length, 5, 'unchanged results must not write again');
  assert.ok(rerun.logs.some(message => message.includes('retaining identical visible reminder IC_103')));
  assert.deepEqual(rerun.failures, []);

  delete github.commits[0].commit.verification;
  await run(github);
  assert.equal(github.comments.length, 4);
  assert.match(github.comments[3].body, /`unknown`: GitHub returned no recognized failure reason/);
  assert.deepEqual(github.comments.map(comment => comment.isMinimized), [true, true, true, false]);
  assert.deepEqual(github.writes.map(write => write.method),
    ['create', 'create', 'minimize', 'create', 'minimize', 'create', 'minimize']);
});

test('does not create a comment for an initially verified PR', async () => {
  const github = new FakeGitHub([generateCommit('a', true, 'valid')]);
  const { logs } = await run(github);
  assert.equal(github.writes.length, 0);
  assert.ok(logs.some(message => message.includes('all commits verified; no prior reminder')));
});

test('verified pushes stay quiet until another unverified commit starts a new cycle', async () => {
  const github = new FakeGitHub();
  await run(github);
  github.setCommits([generateCommit('b', true, 'valid')]);
  await run(github);
  assert.equal(github.comments.length, 2);
  assert.match(github.comments[1].body, /All commits in this PR now have verified signatures/);
  const resolvedWrites = structuredClone(github.writes);

  github.setCommits([generateCommit('c', true, 'valid')]);
  await run(github);
  github.setCommits([generateCommit('d', true, 'valid')]);
  await run(github);
  assert.deepEqual(github.writes, resolvedWrites, 'verified pushes must not publish or hide more comments');

  github.setCommits([generateCommit('e', false, 'unsigned')]);
  await run(github);
  assert.equal(github.comments.length, 3);
  assert.match(github.comments[2].body, /`unsigned`/);
  assert.equal(github.comments[1].isMinimized, true);

  github.setCommits([generateCommit('f', true, 'valid')]);
  await run(github);
  assert.equal(github.comments.length, 4);
  assert.match(github.comments[3].body, /All commits in this PR now have verified signatures/);
  assert.deepEqual(github.comments.map(comment => comment.isMinimized), [true, true, true, false]);

  const nextResolvedWrites = structuredClone(github.writes);
  github.setCommits([generateCommit('1', true, 'valid')]);
  await run(github);
  assert.deepEqual(github.writes, nextResolvedWrites);
});

test('posts a new warning for a new head even when the same unsigned commit remains', async () => {
  const github = new FakeGitHub();
  await run(github);
  github.setCommits([...github.commits, generateCommit('b', true, 'valid')]);
  await run(github);
  assert.equal(github.comments.length, 2);
  assert.equal(github.comments[0].isMinimized, true);
  assert.equal(github.comments[1].isMinimized, false);
  assert.match(github.comments[1].body, /`unsigned`/);
  assert.ok(github.comments[1].body.includes(`Inspected head: [bbbbbbb]`));
});

test('failed publication leaves the prior warning visible', async t => {
  const github = new FakeGitHub();
  await run(github);
  github.commits[0].commit.verification = { verified: true, reason: 'valid' };
  t.mock.method(github, 'createComment', async () => { throw new Error('Comment creation failed'); });
  await assert.rejects(run(github), /Comment creation failed/);
  assert.equal(github.comments.length, 1);
  assert.equal(github.comments[0].isMinimized, false);
  assert.equal(github.writes.length, 1);
});

test('hiding failures warn, continue cleanup, and allow a duplicate-free rerun', async t => {
  for (const [name, generateHideFailure, warningMessage] of [
    ['API error', () => { throw new Error('Comment minimization failed'); }, /Comment minimization failed/],
    ['unconfirmed hiding', () => ({ isMinimized: false }), /GitHub did not confirm/],
  ]) {
    await t.test(name, async t => {
      const github = new FakeGitHub();
      await run(github);
      github.comments.push(generateBotComment('IC_older', marker + '\nEarlier reminder'));
      github.commits[0].commit.verification = { verified: true, reason: 'valid' };
      const hideComment = t.mock.method(github, 'hideComment');
      hideComment.mock.mockImplementationOnce(generateHideFailure);
      const { logs, warnings, failures } = await run(github);
      assert.equal(github.comments.length, 3);
      assert.deepEqual(hideComment.mock.calls.map(call => call.arguments[0]), ['IC_101', 'IC_older']);
      assert.deepEqual(github.comments.map(comment => comment.isMinimized), [false, true, false]);
      assert.match(github.comments[2].body, /All commits in this PR now have verified signatures/);
      assert.equal(warnings.length, 1);
      assert.match(warnings[0], /#123: could not hide obsolete reminder IC_101:/);
      assert.match(warnings[0], warningMessage);
      assert.deepEqual(failures, []);
      assert.ok(logs.some(message => message.includes('1 obsolete comments hidden; failed to hide 1 obsolete comments')));

      github.setCommits([generateCommit('c', true, 'valid')]);
      const rerun = await run(github);
      assert.equal(github.comments.length, 3, 'retry must retain the already-published result');
      assert.deepEqual(github.comments.map(comment => comment.isMinimized), [true, true, false]);
      assert.deepEqual(github.writes.map(write => write.method), ['create', 'create', 'minimize', 'minimize']);
      assert.deepEqual(rerun.failures, []);
    });
  }
});

test('restoring an old unsigned head after failed cleanup starts a new reminder cycle', async t => {
  const github = new FakeGitHub([generateCommit('a', false, 'unsigned')]);
  await run(github);
  const originalWarning = github.comments[0].body;

  github.setCommits([generateCommit('b', true, 'valid')]);
  const hideComment = t.mock.method(github, 'hideComment');
  hideComment.mock.mockImplementationOnce(async () => { throw new Error('Comment minimization failed'); });
  const resolved = await run(github);
  assert.equal(resolved.warnings.length, 1);
  assert.deepEqual(github.comments.map(comment => comment.isMinimized), [false, false]);

  github.setCommits([generateCommit('a', false, 'unsigned')]);
  await run(github);
  assert.equal(github.comments.length, 3, 'the older identical warning must not be reused');
  assert.equal(github.comments[2].body, originalWarning);
  assert.deepEqual(github.comments.map(comment => comment.isMinimized), [true, true, false]);

  github.setCommits([generateCommit('c', true, 'valid')]);
  await run(github);
  assert.equal(github.comments.length, 4);
  assert.match(github.comments[3].body, /All commits in this PR now have verified signatures/);
  assert.deepEqual(github.comments.map(comment => comment.isMinimized), [true, true, true, false]);
});

test('only hides this workflow bot comments, including comments beyond the first page', async () => {
  const github = new FakeGitHub();
  github.comments = [
    { id: '1', body: marker, author: { login: 'contributor', __typename: 'User' } },
    { id: '2', body: marker, author: { login: 'other', __typename: 'Bot' } },
    generateBotComment('3', 'Quoted text: ' + marker),
    ...Array.from({ length: 98 }, (_, i) => ({ id: `human_${i}`, body: 'Discussion', author: null })),
    generateBotComment('old', marker + '\nOld result'),
    generateBotComment('hidden', marker + '\nOlder result', true),
  ];
  await run(github);
  assert.deepEqual(github.writes, [{ method: 'create', id: 'IC_204' }, { method: 'minimize', id: 'old' }]);
  assert.ok(github.comments.slice(0, 101).every(comment => !comment.isMinimized));
});

test('explains email, service failures, and unknown verification reasons safely', async () => {
  const github = new FakeGitHub([
    generateCommit('a', false, 'unverified_email'),
    generateCommit('b', false, 'gpgverify_unavailable'),
    generateCommit('c', false, 'future_reason<script>@someone'),
  ]);
  await run(github);
  const body = github.comments[0].body;
  assert.match(body, /Verify it in your GitHub account settings/);
  assert.match(body, /Rerun this workflow later before rewriting commits/);
  assert.match(body, /`unknown`: GitHub returned no recognized failure reason/);
  assert.doesNotMatch(body, /future_reason|<script>|@someone/);
  assert.match(body, /3 of the 3 inspected/);
});

test('fails with a distinct too-many-commits error while publishing the partial report', async () => {
  const github = new FakeGitHub(Array.from({ length: 250 }, () => generateCommit('a', true, 'valid')));
  github.pr.commits = 251;
  github.pr.head.sha = generateSha('b');
  const { logs, failures } = await run(github);
  assert.match(github.comments[0].body, /Incomplete coverage/);
  assert.match(github.comments[0].body, /remaining commits have not been checked/);
  assert.doesNotMatch(github.comments[0].body, /All commits/);
  assert.equal(failures.length, 1);
  assert.match(failures[0], /Too many commits to review: PR has 251 commits/);
  assert.doesNotMatch(failures[0], /Commit list changed/);
  assert.ok(logs.some(message => message.includes('inspected 250 of 251 commits; 0 unverified (partial coverage)')));
});

test('accepts exactly 250 commits without a coverage error', async () => {
  const github = new FakeGitHub(Array.from({ length: 250 }, () => generateCommit('a', true, 'valid')));
  const { logs, failures } = await run(github);
  assert.deepEqual(failures, []);
  assert.equal(github.writes.length, 0);
  assert.ok(logs.some(message => message.includes('inspected 250 of 250 commits; 0 unverified')));
});

test('logs why a closed PR is skipped', async t => {
  const github = new FakeGitHub();
  github.pr.state = 'closed';
  const listCommits = t.mock.method(github, 'listCommits');
  const { logs } = await run(github);
  assert.deepEqual(logs, ['#123: skipping closed PR.']);
  assert.equal(listCommits.mock.callCount(), 0);
  assert.equal(github.writes.length, 0);
});

test('bounds long comments and explicitly reports omitted rows', async () => {
  const github = new FakeGitHub(Array.from({ length: 250 }, () => generateCommit('a', false, 'gpgverify_unavailable')));
  await run(github);
  assert.ok(github.comments[0].body.length < 65536);
  assert.match(github.comments[0].body, /additional unverified commits omitted/);
});

test('refreshes and posts the reminder when an unrelated base push overlaps inspection', async t => {
  const github = new FakeGitHub();
  github.duringInspection.push(() => { github.pr.base.sha = generateSha('e'); });
  const listCommits = t.mock.method(github, 'listCommits');
  const { logs } = await run(github);
  assert.equal(listCommits.mock.callCount(), 2);
  assert.deepEqual(github.writes.map(write => write.method), ['create']);
  assert.match(github.comments[0].body, /`unsigned`: No signature/);
  assert.ok(logs.some(message => message.includes('refreshing the inspection once')));
});

test('refreshes before rejecting a count changed by a base advance before listCommits', async t => {
  const github = new FakeGitHub([generateCommit('a', false, 'unsigned'), generateCommit('b', true, 'valid')]);
  await run(github);
  const listCommits = t.mock.method(github, 'listCommits');
  listCommits.mock.mockImplementationOnce(async () => {
    github.pr.base.sha = generateSha('e');
    github.setCommits([generateCommit('b', true, 'valid')]);
    return structuredClone(github.commits);
  });

  const { logs, failures } = await run(github);
  assert.equal(listCommits.mock.callCount(), 2);
  assert.deepEqual(failures, []);
  assert.ok(logs.some(message => message.includes('refreshing the inspection once')));
  assert.equal(github.comments.length, 2);
  assert.equal(github.comments[0].isMinimized, true);
  assert.equal(github.comments[1].isMinimized, false);
  assert.match(github.comments[1].body, /All commits in this PR now have verified signatures/);
  assert.deepEqual(github.writes.map(write => write.method), ['create', 'create', 'minimize']);
});

test('fails visibly after a second base advance without overwriting the existing comment', async t => {
  const github = new FakeGitHub();
  await run(github);
  const original = github.comments[0].body;
  github.duringInspection.push(
    () => { github.pr.base.sha = generateSha('1'); },
    () => { github.pr.base.sha = generateSha('2'); },
  );
  const listCommits = t.mock.method(github, 'listCommits');
  await assert.rejects(run(github), /Base branch advanced again/);
  assert.equal(listCommits.mock.callCount(), 2);
  assert.equal(github.writes.length, 1);
  assert.equal(github.comments[0].body, original);
});

test('the one-refresh limit also applies when both base advances change the returned count', async t => {
  const github = new FakeGitHub([
    generateCommit('a', false, 'unsigned'),
    generateCommit('b', false, 'unsigned'),
    generateCommit('c', true, 'valid'),
  ]);
  await run(github);
  const previous = structuredClone(github.comments);
  const listCommits = t.mock.method(github, 'listCommits', async () => {
    github.pr.base.sha = github.commits[0].sha;
    github.setCommits(github.commits.slice(1));
    return structuredClone(github.commits);
  });
  await assert.rejects(run(github), /Base branch advanced again/);
  assert.equal(listCommits.mock.callCount(), 2);
  assert.deepEqual(github.comments, previous);
  assert.deepEqual(github.writes.map(write => write.method), ['create']);
});

test('does not publish stale results after the head, base ref, or open state changes', async t => {
  for (const [name, change] of [
    ['head', github => { github.pr.head.sha = generateSha('b'); }],
    ['base ref', github => { github.pr.base.ref = 'release/v2.4'; }],
    ['closed', github => { github.pr.state = 'closed'; }],
  ]) {
    await t.test(name, async () => {
      const github = new FakeGitHub();
      github.duringInspection.push(() => change(github));
      const { logs } = await run(github);
      assert.equal(github.writes.length, 0);
      assert.ok(logs.some(message => message.includes('PR changed during inspection')));
    });
  }
});

test('API errors and inconsistent commit lists leave existing comments intact', async t => {
  for (const [name, updateState, expectedError] of [
    ['API error', (github, t) => {
      t.mock.method(github, 'listCommits', async () => { throw new Error('GitHub API unavailable'); });
    }, /GitHub API unavailable/],
    ['missing commit', github => { github.pr.commits = 2; }, /Commit list changed or is incomplete: expected 2 commits/],
    ['wrong head', github => { github.pr.head.sha = generateSha('b'); }, /Commit list changed or is incomplete: expected 1 commits/],
  ]) {
    await t.test(name, async t => {
      const github = new FakeGitHub();
      await run(github);
      const previous = github.comments[0].body;
      updateState(github, t);
      const output = { logs: [], warnings: [], failures: [] };
      await assert.rejects(run(github, output), expectedError);
      assert.equal(github.comments[0].body, previous);
      assert.equal(github.writes.length, 1);
      assert.deepEqual(output.failures, [], 'ordinary API or snapshot errors must not report the size limit');
    });
  }
});
