// Injected by check.py only; the preview itself loads no external scripts.
(() => {
  const assert = (ok, label) => { if (!ok) throw Error(label); };
  const click = key => {
    const root = document.querySelector('dialog[open]') || document;
    const b = root.querySelector(`[data-a="${key}"]`);
    assert(b && !b.disabled, `Missing control: ${key}`);
    b.click();
  };
  const input = (id, value) => {
    const el = document.getElementById(id);
    el.value = value;
    el.dispatchEvent(new Event('input', { bubbles: true }));
  };
  const visible = text => document.body.innerText.includes(text);

  function profiles() {
    click('web:go:Settings');
    click('web:tab:Execution');
    input('p-rounds', 17);
    input('p-strategy', 'Step by step');
    click('web:save');
    click('web:go:Connections');
    click('web:profile:1');
    input('p-host', 'bad host');
    click('web:link:1');
    assert(visible('Invalid connection details'), 'Invalid SSH host accepted');
    input('p-host', 'build.example.org');
    input('p-port', 8123);
    assert(visible('127.0.0.1:8123:127.0.0.1:7860'), 'Tunnel must use loopback');
    click('web:link:1');
    assert(visible('Server review'), 'Remote sample workspace missing');
    click('web:go:Settings');
    assert(document.getElementById('p-rounds').value === '20', 'Local settings leaked');
    click('web:go:Connections');
    click('web:disconnect');
    assert(visible('Disconnected'), 'Did not disconnect');
    click('web:profile:0');
    click('web:link:0');
    assert(visible('Feature development'), 'Local workspace not restored');
  }

  function decisions() {
    click('web:go:Approvals');
    click('web:run:0:0');
    assert(visible('Approval required'), 'No decision gate');
    click('deny');
    assert(visible('Denied') && visible('5 / 7 done'), 'Deny did not stop the run');
    click('web:go:Overview');
    click('open:0');
    click('simulate');
    assert(document.getElementById('strategy').selectedIndex === 1, 'Run mode lost');
    click('start');
    for (let i = 0; i < 4; i++) click('advance');
    assert(visible('Approval required'), 'Simulation bypassed approval');
    click('allow');
    click('advance');
    assert(visible('Complete'), 'Simulation did not finish');
  }

  function rejectMalformedGate() {
    click('web:go:Overview');
    click('create');
    click('import');
    const draft = {
      name: 'Gate check',
      nodes: [
        { id: 1, kind: 'Trigger', name: 'Start', brief: 'Start' },
        { id: 2, kind: ['Approval'], name: 'Review', brief: 'Approve?' },
      ],
      edges: [[1, 2]],
    };
    input('json', JSON.stringify(draft));
    click('parse');
    assert(visible('Invalid step or duplicate ID'), 'Non-string approval kind accepted');
    draft.nodes[1].kind = 'Approval';
    input('json', JSON.stringify(draft));
    click('parse');
    assert(visible('Review draft'), 'Valid approval kind rejected');
    click('close');
  }

  try {
    profiles();
    decisions();
    rejectMalformedGate();
    click('web:go:Overview');
    click('create');
    click('blank');
    click('saveDraft');
    click('options');
    click('publish');
    assert(visible('Fix before continuing'), 'Invalid draft published');
    assert(!performance.getEntriesByType('resource').length, 'Unexpected resource');
    document.body.removeAttribute('class');
    document.body.dataset.result = 'passed';
  } catch (error) {
    document.body.textContent = String(error.stack || error);
  }
})();
