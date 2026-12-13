// The part of the Socket.IO client the pairing page uses, over WebSocket only.
function io() {
  const handlers = {};
  const acks = {};
  let nextAck = 0;
  let ws;
  const fire = (name, data) => (handlers[name] || []).forEach((handler) => handler(data));

  function open() {
    ws = new WebSocket(location.origin.replace(/^http/, 'ws') + '/socket.io/?EIO=4&transport=websocket');
    ws.onmessage = ({ data }) => {
      if (data.startsWith('0')) ws.send('40');
      else if (data === '2') ws.send('3');
      else if (data.startsWith('40')) fire('connect');
      else if (data === '41') {
        // The desktop ended it (rejected or revoked): no reconnect, as Socket.IO's client.
        ws.onclose = null;
        ws.close();
        fire('disconnect');
      } else if (data.startsWith('42')) fire(...JSON.parse(data.slice(2)));
      else if (data.startsWith('43')) {
        const start = data.indexOf('[');
        const id = data.slice(2, start);
        if (acks[id]) acks[id](...JSON.parse(data.slice(start)));
        delete acks[id];
      }
    };
    ws.onclose = () => {
      fire('disconnect');
      setTimeout(open, 2000);
    };
  }

  open();
  return {
    on(name, handler) {
      (handlers[name] = handlers[name] || []).push(handler);
    },
    emit(name, data, ack) {
      if (ws.readyState !== WebSocket.OPEN) return;
      let id = '';
      if (ack) {
        id = nextAck++;
        acks[id] = ack;
      }
      ws.send('42' + id + JSON.stringify([name, data]));
    }
  };
}
