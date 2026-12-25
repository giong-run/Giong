-- wrk script: $TOKENS tokens of $DIR/$ALG.txt in turn.
local reqs = {}
local n = tonumber(os.getenv("TOKENS"))
for line in io.lines(os.getenv("DIR") .. "/" .. os.getenv("ALG") .. ".txt") do
  if #reqs >= n then break end
  reqs[#reqs + 1] = "GET /me HTTP/1.1\r\nHost: t\r\nAuthorization: Bearer " .. line .. "\r\n\r\n"
end
local i = 0
request = function() i = i % #reqs + 1; return reqs[i] end
