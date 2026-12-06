import '@unocss/reset/tailwind.css'
import 'virtual:uno.css'
import { api } from './api'
import { App } from './app'
import { fromPassword, loadKey, saveKey } from './crypto'

const root = document.getElementById('app')!

function renderLogin() {
  root.className = 'flex items-center justify-center h-full bg-gray-100'
  root.innerHTML = `
    <form class="bg-white border border-gray-200 rounded-lg shadow-sm p-8 w-96 space-y-4">
      <div class="text-base font-semibold text-gray-800">remote</div>
      <input type="password" placeholder="Password or token" autofocus
        class="w-full border border-gray-200 rounded px-3 py-2 text-base focus:outline-none focus:border-blue-400" />
      <button type="submit"
        class="w-full bg-blue-600 hover:bg-blue-700 text-white rounded py-2 text-base">Sign in</button>
      <div class="text-base text-red-600 hidden" data-err></div>
    </form>`
  const form = root.querySelector('form')!
  const input = form.querySelector('input')!
  const err = form.querySelector('[data-err]') as HTMLElement
  form.onsubmit = async (e) => {
    e.preventDefault()
    err.classList.add('hidden')
    try {
      // The password stays in this page: only a token derived from it is
      // sent, and the encryption key derived from it is kept locally.
      const { auth, key } = await fromPassword(input.value)
      await api.login(auth)
      await saveKey(key)
      location.reload()
    } catch (ex: any) {
      err.textContent = ex.message
      err.classList.remove('hidden')
    }
  }
}

async function boot() {
  let loggedIn = false
  try {
    await api.me()
    loggedIn = true
  } catch {}
  // A session without a stored key (e.g. site data partly cleared) can't
  // decrypt anything, so it needs the password again too.
  const key = loggedIn ? await loadKey() : undefined
  if (key) new App(key).mount(root)
  else renderLogin()
}

void boot()
