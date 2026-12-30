import { expect } from "chai";
import { Result } from "ethers";

import { CHARLIE } from "../helpers/account";
import {
    deployTestEvmInput,
    prepareSignedTx,
    send,
    sendEvmMine,
    sendGetBlockNumber,
    sendRawTransaction,
} from "../helpers/rpc";

describe("Evm Input", function () {
    it("should be executed again in the next block when its block is mined during the execution", async function () {
        this.timeout(120000);

        const contract = await deployTestEvmInput();
        await contract.waitForDeployment();

        // blocks are mined by `evm_mine` from here on, so the test decides when the pending block changes
        await send("stratus_disableMiner");
        try {
            const slowBlock = (await sendGetBlockNumber()) + 1;
            const signedTx = await prepareSignedTx({
                contract,
                account: CHARLIE,
                methodName: "heavyComputation",
                methodParameters: [slowBlock],
            });

            // the request resolves once the transaction is saved to the pending block
            const sending = sendRawTransaction(signedTx);

            // mines the pending block while the transaction runs its slow execution in it
            await new Promise((resolve) => setTimeout(resolve, 50));
            expect(await send("stratus_pendingTransactionsCount")).to.eq(0, "the transaction is still executing");
            await sendEvmMine();

            const txHash = await sending;
            await sendEvmMine();

            const receipt = await send("eth_getTransactionReceipt", [txHash]);
            const event = contract.interface.parseLog(receipt.logs[0])?.args as Result;
            expect(parseInt(receipt.blockNumber, 16)).to.eq(slowBlock + 1);
            expect(event.blockNumber).to.eq(slowBlock + 1);
            expect(event.isSlow).to.be.false;
            expect(await contract.getExecutions()).to.eq(1);
        } finally {
            await send("stratus_enableMiner");
        }
    });
});
