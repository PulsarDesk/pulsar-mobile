import { describe, expect, it, beforeEach } from 'vitest';
import {
	couch, _resetCouch, recordGamePlay, addPlayTime, toggleFav, isFav, playTime,
	saveLibrary, titleFor, artFor, couchGameStarted, couchGameEnded, forgetRecentGame,
} from './store.js';

describe('couch store (mobile)', () => {
	beforeEach(() => _resetCouch());

	it('keeps one recent entry per host + game and sums play time', () => {
		recordGamePlay('641 724 395', 'g1', 'Game 1');
		addPlayTime('641724395', 'g1', 30 * 60000);
		recordGamePlay('641724395', 'g1', 'Game 1');
		addPlayTime('641724395', 'g1', 95 * 60000);
		expect(couch.recent.length).toBe(1);
		expect(couch.recent[0].target).toBe('641724395');
		expect(playTime(couch.recent[0].playMs)).toEqual({ h: 2, m: 5 });
		forgetRecentGame('641724395', 'g1');
		expect(couch.recent).toEqual([]);
	});

	it('stars and unstars per host', () => {
		expect(toggleFav('641 724 395', 'g1', 'G')).toBe(true);
		expect(isFav('641724395', 'g1')).toBe(true);
		expect(toggleFav('641724395', 'g1', 'G')).toBe(false);
		expect(couch.favs).toEqual([]);
	});

	it('stores a list without the desktop entry and names games from it', () => {
		saveLibrary('641724395', [
			{ id: 'desktop', title: 'Desktop', kind: 'desktop', image: 'data:desk' },
			{ id: 'g1', title: 'Hades', kind: 'steam', image: 'data:cover' },
		]);
		expect(couch.libs['641724395'].games.map((g) => g.id)).toEqual(['g1']);
		expect(titleFor('641724395', 'g1')).toBe('Hades');
		expect(artFor('641724395', '')).toBe('data:desk');
		expect(artFor('641724395', 'g1')).toBe('data:cover');
	});

	it('times a game-mode stream per slot', () => {
		saveLibrary('641724395', [{ id: 'g1', title: 'Hades', kind: 'steam' }]);
		couchGameStarted('641724395', 'g1', 0);
		expect(couch.recent[0]).toMatchObject({ gameId: 'g1', title: 'Hades' });
		couch.recent[0].playMs = 0;
		couchGameEnded(1); // another slot: nothing
		expect(couch.recent[0].playMs).toBe(0);
	});
});
