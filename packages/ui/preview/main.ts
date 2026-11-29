import { mount } from 'svelte';
import '../src/styles.css';
import App from './app.svelte';

const target = document.getElementById('app')!;
const params = new URLSearchParams(location.search);
if (params.has('button-pilot')) {
  void import('./button-pilot.svelte').then(({ default: ButtonPilot }) =>
    mount(ButtonPilot, { target })
  );
} else if (params.has('library-review')) {
  void import('./library-review.svelte').then(({ default: LibraryReview }) =>
    mount(LibraryReview, { target })
  );
} else {
  mount(App, { target });
}
