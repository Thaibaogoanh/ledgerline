import http from 'k6/http';
import { check } from 'k6';

export const options = {
  scenarios: {
    orders: {
      executor: 'constant-arrival-rate',
      rate: Number(__ENV.RATE || 1000),
      timeUnit: '1s',
      duration: __ENV.DURATION || '30s',
      preAllocatedVUs: 32,
      maxVUs: 512,
    },
  },
  thresholds: {
    http_req_failed: ['rate<0.001'],
    http_req_duration: ['p(99)<100'],
  },
};

let sequence = 0;

export default function () {
  sequence += 1;
  const id = `${__VU}-${__ITER}-${sequence}`;
  const payload = JSON.stringify({
    clientOrderId: `load-${id}`,
    accountId: __VU,
    symbol: 'LOAD',
    side: 'BUY',
    price: 10000,
    quantity: 1,
  });
  const response = http.post(
    `${__ENV.BASE_URL || 'http://localhost:8080'}/api/v1/orders`,
    payload,
    { headers: { 'Content-Type': 'application/json' } },
  );
  check(response, { accepted: (r) => r.status === 202 });
}
