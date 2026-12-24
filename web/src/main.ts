import { mount } from 'svelte'
import App from './App.svelte'
import './app.css'
import { pretend } from './demo.ts'

if (__DEMO__) pretend()

mount(App, { target: document.getElementById('app')! })

if (import.meta.env.PROD && !__DEMO__ && 'serviceWorker' in navigator)
  addEventListener('load', () => void navigator.serviceWorker.register('/sw.js').catch(() => {}))
