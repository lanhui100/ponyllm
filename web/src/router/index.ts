import { createRouter, createWebHistory } from 'vue-router';
import DashboardView from '../views/DashboardView.vue';
import GovernanceView from '../views/GovernanceView.vue';
import RecorderView from '../views/RecorderView.vue';
import TokensView from '../views/TokensView.vue';
import UsersView from '../views/UsersView.vue';
import ConnectView from '../views/ConnectView.vue';

const router = createRouter({
  history: createWebHistory(),
  routes: [
    { path: '/', redirect: '/dashboard' },
    { path: '/dashboard', name: 'dashboard', component: DashboardView },
    { path: '/governance', name: 'governance', component: GovernanceView },
    { path: '/recorder', name: 'recorder', component: RecorderView },
    { path: '/tokens', name: 'tokens', component: TokensView },
    { path: '/users', name: 'users', component: UsersView },
    { path: '/connect', name: 'connect', component: ConnectView },
    { path: '/:pathMatch(.*)*', redirect: '/dashboard' },
  ],
});

export default router;
