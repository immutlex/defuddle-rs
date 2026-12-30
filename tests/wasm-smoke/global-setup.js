const { spawn } = require('child_process');
const { once } = require('events');
const readline = require('readline');

// Starts the static server and waits for it to say that it is listening, or to
// exit. No clock takes part.
module.exports = async () => {
  const server = spawn(process.execPath, ['static-server.cjs', '4173', '../..'], {
    cwd: __dirname,
    stdio: ['ignore', 'pipe', 'inherit'],
  });
  await new Promise((resolve, reject) => {
    readline.createInterface({ input: server.stdout }).once('line', resolve);
    server.once('error', reject);
    server.once('exit', (code) => {
      reject(new Error(`the static server exited with ${code} before listening`));
    });
  });

  return async () => {
    if (server.exitCode === null && server.signalCode === null) {
      const exited = once(server, 'exit');
      server.kill();
      await exited;
    }
  };
};
