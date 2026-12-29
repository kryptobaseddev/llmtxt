import { after } from 'node:test';

// Set the URL before the Redis clients load, only in the two Redis test processes.
if (process.env.REDIS_TEST_URL) process.env.REDIS_URL = process.env.REDIS_TEST_URL;

after(async () => {
  const { disconnectRedis } = await import('../../lib/redis.js');
  await disconnectRedis();
});
