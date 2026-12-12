// Approval cards label the action's platform. Unknown ids must still read as
// a word, never a raw lowercase id (seen live: "whatsapp", "gcal").
const test = require('node:test');
const assert = require('node:assert/strict');
const { platformLabel, cardPlatformLabel } = require('../dist/web/fragments');

test('known platforms get their product names', () => {
  assert.equal(platformLabel('gmail'), 'Gmail');
  assert.equal(platformLabel('whatsapp'), 'WhatsApp');
  assert.equal(platformLabel('gcal'), 'Calendar');
  assert.equal(platformLabel('linkedin'), 'LinkedIn');
  assert.equal(platformLabel('imessage'), 'iMessage');
});

test('missing platform defaults to Gmail, unknown ids are capitalized', () => {
  assert.equal(platformLabel(undefined), 'Gmail');
  assert.equal(platformLabel('newthing'), 'Newthing');
});

// Instagram DMs arrive through SocialAPI: the card names the network, never
// the "socialapi" plumbing (seen live as "Socialapi" on Julie's DM).
test('social cards name their network from the sender or the subject', () => {
  assert.equal(cardPlatformLabel({ platform: 'socialapi', fromEmail: 'juliemauskop <socialapi:instagram:1174961678327487>' }), 'Instagram');
  assert.equal(cardPlatformLabel({ platform: 'socialapi', fromEmail: 'Julie', subject: '[Instagram DM from Julie]' }), 'Instagram');
  assert.equal(cardPlatformLabel({ platform: 'socialapi', fromEmail: 'kay <socialapi:facebook:9>' }), 'Facebook');
  assert.equal(cardPlatformLabel({ platform: 'socialapi', fromEmail: 'someone' }), 'Social');
  assert.equal(cardPlatformLabel({ platform: 'gmail', fromEmail: 'a@example.com' }), 'Gmail');
  assert.equal(platformLabel('socialapi'), 'Social');
});
