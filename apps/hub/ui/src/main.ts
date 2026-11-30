import '@whalerein/ui/styles.css';
import './app.css';
import { mount } from 'svelte';
import App from './App.svelte';
import { applyStoredTheme } from './lib/theme';

applyStoredTheme();

const target = document.getElementById('app');
if (!target) throw new Error('WhaleRein Hub UI is missing its mount target');

mount(App, { target });
