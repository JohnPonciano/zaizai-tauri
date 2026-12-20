const invoke = window.__TAURI__.core.invoke
const byId = id => document.getElementById(id)
const TITLES = { overview: 'Visão geral', folders: 'Pastas liberadas', resources: 'Recursos', account: 'Sua conta' }
let state = null
let section = 'overview'
let busy = false

function message(text, error = false, ok = false) {
  const el = byId('status')
  el.textContent = text
  el.classList.toggle('error', error)
  el.classList.toggle('feedback-ok', ok)
}

function statusOf(s) {
  if (!s?.paired) return { text: 'Não conectado', color: '#8b8b8b' }
  if (!s.computerAccessGranted) return { text: 'Somente nuvem', color: '#f5c542' }
  if (s.paused) return { text: 'Pausado — usando a nuvem', color: '#f5c542' }
  return s.status === 'connected'
    ? { text: 'Conectado neste PC', color: '#4ade80' }
    : { text: 'Reconectando…', color: '#8b8b8b' }
}

function showSection(name) {
  if ((name === 'folders' || name === 'resources') && !state?.paired) name = 'account'
  section = name
  for (const panel of document.querySelectorAll('[data-panel]')) {
    panel.classList.toggle('hidden', panel.dataset.panel !== section)
  }
  for (const button of document.querySelectorAll('[data-section]')) {
    if (button.dataset.section === section) button.setAttribute('aria-current', 'page')
    else button.removeAttribute('aria-current')
    button.disabled = busy || ((button.dataset.section === 'folders' || button.dataset.section === 'resources') && !state?.paired)
  }
  byId('page-title').textContent = TITLES[section]
}

function renderFolders(s) {
  const container = byId('folders')
  container.replaceChildren()
  if (!s.workspaces?.length) {
    const empty = document.createElement('div')
    empty.className = 'empty'
    empty.textContent = 'Nenhuma pasta liberada. Os bots não acessam arquivos até você adicionar uma.'
    container.appendChild(empty)
    return
  }
  for (const path of s.workspaces) {
    const row = document.createElement('div')
    row.className = 'folder'
    const label = document.createElement('span')
    label.textContent = path
    const actions = document.createElement('span')
    actions.className = 'row'
    const open = document.createElement('button')
    open.type = 'button'
    open.className = 'secondary'
    open.textContent = 'Abrir no explorador'
    open.disabled = busy
    open.addEventListener('click', () => perform(() => invoke('open_workspace', { path }), 'Pasta aberta no explorador.', true))
    const remove = document.createElement('button')
    remove.type = 'button'
    remove.className = 'secondary'
    remove.textContent = 'Revogar'
    remove.disabled = busy
    remove.addEventListener('click', () => perform(() => invoke('remove_workspace', { path }), 'Acesso à pasta revogado.', true))
    actions.append(open, remove)
    row.append(label, actions)
    container.appendChild(row)
  }
}

function render(next) {
  state = next
  const granted = state.computerAccessGranted === true
  const st = statusOf(state)
  byId('top-status').textContent = st.text
  byId('top-dot').style.background = st.color
  byId('side-status').textContent = st.text
  byId('side-dot').style.background = st.color
  byId('version').textContent = `App ${state.version || ''}`

  byId('login-card').classList.toggle('hidden', state.paired)
  byId('consent-card').classList.toggle('hidden', !state.paired || granted)
  byId('authorized-view').classList.toggle('hidden', !granted)
  byId('paused-banner').classList.toggle('hidden', !(granted && state.paused))
  byId('server-banner').classList.toggle('hidden', !state.serverMessage)
  if (state.serverMessage) byId('server-message').textContent = state.serverMessage
  byId('authorize-btn').disabled = busy || !state.paired || !byId('confirm').checked

  byId('account-badge').classList.toggle('hidden', !state.paired)
  byId('login').classList.toggle('hidden', state.paired)
  byId('login').disabled = busy || state.deviceLogin?.waiting === true
  byId('ov-login').disabled = busy || state.deviceLogin?.waiting === true
  byId('logout').classList.toggle('hidden', !state.paired)
  byId('cancel-login').classList.toggle('hidden', !state.deviceLogin?.waiting)
  byId('cancel-login-overview').classList.toggle('hidden', !state.deviceLogin?.waiting)
  const loginMsg = state.deviceLogin?.error ||
    (state.deviceLogin?.waiting ? 'Conclua o login no navegador e volte para cá. Depois autorize este computador na Visão geral.' : '')
  byId('login-message').textContent = loginMsg
  byId('login-message-account').textContent = loginMsg
  byId('account-message').textContent = state.paired
    ? 'Conta conectada. Os acessos deste computador são gerenciados nas seções Pastas liberadas e Recursos.'
    : 'O navegador vai abrir para você entrar e autorizar este computador. Não precisa copiar nenhum código.'

  byId('browser').textContent = state.browser
    ? `${state.browser} encontrado. Os perfis dos bots ficam separados do seu navegador pessoal.`
    : 'Chrome/Edge não encontrado. Instale um deles para usar os sistemas no navegador local.'

  for (const [id, key] of [['allow-shell', 'allowShell'], ['allow-clipboard', 'allowClipboardRead']]) {
    byId(id).checked = state[key] === true
    byId(id).disabled = busy
  }
  byId('d-paused').checked = state.paused === true
  byId('d-paused').disabled = busy || !granted
  byId('d-autostart').checked = state.autoStart === true
  byId('d-autostart').disabled = busy
  byId('d-update').textContent = state.updateReady ? 'Reiniciar para atualizar' : 'Procurar atualizações'

  const system = byId('d-system')
  system.replaceChildren()
  for (const text of [
    `Computador: ${state.machineName || '—'} (${state.platform || '—'})`,
    `Conta: ${state.paired ? 'conectada' : 'não conectada'}`,
    `Autorização do PC: ${granted ? 'autorizado' : 'somente nuvem'}`,
    `Navegador local: ${state.browser || 'Chrome/Edge não encontrado'}`,
  ]) {
    const item = document.createElement('li')
    item.textContent = text
    system.appendChild(item)
  }

  renderFolders(state)

  const summary = byId('summary')
  summary.replaceChildren()
  for (const text of [
    `Navegador local: perfis separados por bot${state.browser ? ` (${state.browser})` : ' — falta instalar Chrome/Edge'}.`,
    ...(state.workspaces?.length ? state.workspaces.map(path => `Pasta: ${path}`) : ['Arquivos: nenhuma pasta liberada.']),
    `Terminal: ${state.allowShell ? 'permitido, sujeito às aprovações do chat' : 'desligado'}.`,
    `Leitura da área de transferência: ${state.allowClipboardRead ? 'permitida' : 'desligada'}.`,
  ]) {
    const item = document.createElement('li')
    item.textContent = text
    summary.appendChild(item)
  }
  showSection(section)
}

async function perform(action, success, ok = false) {
  if (busy) return
  busy = true
  byId('confirm').checked = false
  if (state) render(state)
  message('')
  try {
    const next = await action()
    if (next) state = next
    if (success) message(success, false, ok)
  } catch (error) {
    message(typeof error === 'string' ? error : (error?.message || String(error)), true)
  } finally {
    busy = false
    if (state) render(state)
  }
}

const login = () => perform(() => invoke('start_login'))
byId('login').addEventListener('click', login)
byId('ov-login').addEventListener('click', login)
byId('cancel-login').addEventListener('click', () => perform(() => invoke('cancel_login')))
byId('cancel-login-overview').addEventListener('click', () => perform(() => invoke('cancel_login')))
byId('logout').addEventListener('click', () => perform(() => invoke('logout')))
byId('confirm').addEventListener('change', () => { if (state) render(state) })
byId('authorize-btn').addEventListener('click', () => {
  if (!byId('confirm').checked) return
  void perform(() => invoke('complete_setup', { value: { browserAccepted: true } }), 'Este computador foi autorizado.', true)
})
for (const button of document.querySelectorAll('.cloud-only-btn')) {
  button.addEventListener('click', () => {
    void perform(() => invoke('cloud_only'), 'Somente nuvem. Você pode autorizar este PC quando quiser.', true)
  })
}
byId('resume-btn').addEventListener('click', () => {
  const paused = false
  void perform(() => invoke('set_paused', { value: paused }), 'Uso deste PC retomado.', true)
})
byId('d-paused').addEventListener('change', () => {
  const paused = byId('d-paused').checked
  void perform(() => invoke('set_paused', { value: paused }), paused ? 'Computador pausado — bots na nuvem.' : 'Computador retomado.', true)
})
byId('d-autostart').addEventListener('change', () => {
  const autoStart = byId('d-autostart').checked
  void perform(() => invoke('set_autostart', { value: autoStart }), 'Configuração salva.', true)
})
byId('d-open-web').addEventListener('click', () => perform(() => invoke('open_web')))
byId('open-web-cloud').addEventListener('click', () => {
  void perform(async () => {
    await invoke('cloud_only')
    return invoke('open_web')
  })
})
byId('d-update').addEventListener('click', () => perform(() => invoke('install_update')))
for (const button of document.querySelectorAll('[data-section]')) {
  button.addEventListener('click', () => showSection(button.dataset.section))
}
for (const button of document.querySelectorAll('[data-folder]')) {
  button.addEventListener('click', () => perform(() => invoke('pick_workspace', { location: button.dataset.folder || null }), 'Escolha de pasta atualizada.', true))
}
for (const id of ['allow-shell', 'allow-clipboard']) {
  byId(id).addEventListener('change', () => {
    const permissions = {
      allowShell: byId('allow-shell').checked,
      allowClipboardRead: byId('allow-clipboard').checked,
    }
    void perform(() => invoke('save_permissions', { value: permissions }), 'Recursos atualizados.', true)
  })
}
byId('check-access').addEventListener('click', async () => {
  if (busy) return
  await perform(async () => {
    const checked = await invoke('check_access')
    byId('verification').textContent = [
      checked.paired ? '✓ Conta conectada' : '— Falta entrar na conta',
      checked.browser ? `✓ ${checked.browser} encontrado` : '— Falta instalar Chrome/Edge para navegar',
      ...checked.folders.map(folder => `${folder.ok ? '✓ Leitura disponível' : '— Sem acesso de leitura'}: ${folder.path}`),
      'O teste não executa comandos, não escreve arquivos e não captura a tela.',
    ].join('\n')
    return null
  })
})

invoke('get_state').then(render).catch(error => message(String(error), true))
window.setInterval(() => {
  if (!busy) invoke('get_state').then(next => { if (!busy) render(next) }).catch(() => {})
}, 2500)
